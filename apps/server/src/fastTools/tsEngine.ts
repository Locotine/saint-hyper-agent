// FILE: tsEngine.ts
// Purpose: Pure TypeScript FastToolsEngine fallback implementing the exact same
//          contract, path-containment rules, hashline anchors, and atomic rollback
//          guarantees as the native Rust `fast_tools_host`.
// Layer: Fast Tools core

import { readdir, readFile, realpath, stat } from "node:fs/promises";
import path from "node:path";

import {
  FAST_TOOLS_DEFAULT_READ_LINES,
  FAST_TOOLS_DEFAULT_SEARCH_LIMIT,
  FAST_TOOLS_MAX_FILE_BYTES,
  FAST_TOOLS_MAX_READ_LINES,
  FAST_TOOLS_MAX_SEARCH_CONTEXT,
  FAST_TOOLS_MAX_SEARCH_LIMIT,
  type FastToolsAnchorWindow,
  type FastToolsLineEdit,
  type FastToolsPatchLinesRequest,
  type FastToolsPatchLinesResponse,
  type FastToolsPatchStructuredRequest,
  type FastToolsPatchStructuredResponse,
  type FastToolsReadRequest,
  type FastToolsReadResponse,
  type FastToolsReplaceFileSummary,
  type FastToolsReplaceInFilesRequest,
  type FastToolsReplaceInFilesResponse,
  type FastToolsSearchMatch,
  type FastToolsSearchRequest,
  type FastToolsSearchResponse,
  type FastToolsSyntaxCheckRequest,
  type FastToolsSyntaxResult,
} from "@saint/contracts";

import { isContainedPath } from "../workspace/realPathContainment.ts";
import type { FastToolsEngine } from "./engine.ts";
import {
  computeFileEtag,
  computeLineHash,
  formatHashLine,
  isLikelyBinaryBytes,
  joinFileText,
  parseAnchor,
  splitFileText,
} from "./hashline.ts";
import { checkSyntaxTsFallback, extractOutline } from "./outline.ts";
import {
  FastToolsError,
  readWorkspaceTextFile,
  writeWorkspaceFileAtomic,
} from "./paths.ts";
import { applyStructuredOps, detectStructuredFormat } from "./structured.ts";

const DEFAULT_IGNORED_DIRS = new Set([
  ".git",
  "node_modules",
  "target",
  ".turbo",
  ".next",
  "dist",
  "build",
  "out",
  ".cache",
]);

const MAX_SEARCH_FILES = 15_000;
const STALE_WINDOW_RADIUS = 5;

function escapeRegExp(literal: string): string {
  return literal.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

/** Compile a workspace-relative glob (supporting `**`, `*`, `?`, `{a,b}`) to RegExp. */
export function compileWorkspaceGlob(glob: string): RegExp {
  const normalized = glob.trim().replaceAll("\\", "/").replace(/^\.\//, "");
  let pattern = "^";
  let i = 0;
  while (i < normalized.length) {
    const ch = normalized[i]!;
    if (ch === "*" && normalized[i + 1] === "*") {
      if (normalized[i + 2] === "/") {
        pattern += "(?:.*/)?";
        i += 3;
      } else {
        pattern += ".*";
        i += 2;
      }
      continue;
    }
    if (ch === "*") {
      pattern += "[^/]*";
      i += 1;
      continue;
    }
    if (ch === "?") {
      pattern += "[^/]";
      i += 1;
      continue;
    }
    if (ch === "{") {
      const close = normalized.indexOf("}", i + 1);
      if (close > i) {
        const alts = normalized
          .slice(i + 1, close)
          .split(",")
          .map((alt) => escapeRegExp(alt.trim()));
        pattern += `(?:${alts.join("|")})`;
        i = close + 1;
        continue;
      }
    }
    pattern += escapeRegExp(ch);
    i += 1;
  }
  pattern += "$";
  return new RegExp(pattern);
}

interface GitIgnoreRule {
  readonly negated: boolean;
  readonly dirOnly: boolean;
  readonly regex: RegExp;
}

function compileGitIgnoreLine(rawLine: string, baseRelDir: string): GitIgnoreRule | null {
  const line = rawLine.trim();
  if (line.length === 0 || line.startsWith("#")) return null;
  let pattern = line;
  let negated = false;
  if (pattern.startsWith("!")) {
    negated = true;
    pattern = pattern.slice(1);
  }
  let dirOnly = false;
  if (pattern.endsWith("/")) {
    dirOnly = true;
    pattern = pattern.slice(0, -1);
  }
  if (pattern.length === 0) return null;
  const anchored = pattern.includes("/");
  const cleanPattern = pattern.replace(/^\//, "");
  const prefix = baseRelDir ? `${escapeRegExp(baseRelDir)}/` : "";
  const globSource = compileWorkspaceGlob(cleanPattern).source.slice(1, -1);
  const full = anchored
    ? `^${prefix}${globSource}(?:/.*)?$`
    : `^${prefix}(?:.*/)?${globSource}(?:/.*)?$`;
  return { negated, dirOnly, regex: new RegExp(full) };
}

function isIgnoredByRules(
  relPosix: string,
  isDir: boolean,
  rules: readonly GitIgnoreRule[],
): boolean {
  let ignored = false;
  for (const rule of rules) {
    if (rule.dirOnly && !isDir) {
      // Directory rules also ignore everything inside that directory.
      if (rule.regex.test(relPosix)) {
        ignored = !rule.negated;
      }
      continue;
    }
    if (rule.regex.test(relPosix)) {
      ignored = !rule.negated;
    }
  }
  return ignored;
}

interface WalkedFile {
  readonly relativePath: string;
  readonly absolutePath: string;
  readonly mode: number;
}

async function walkWorkspaceFiles(
  cwd: string,
  globFilter?: string,
): Promise<{ readonly canonicalRoot: string; readonly files: WalkedFile[] }> {
  let canonicalRoot: string;
  try {
    canonicalRoot = await realpath(cwd);
  } catch {
    throw new FastToolsError("not_found", `Workspace root "${cwd}" does not exist.`);
  }
  const globRegex = globFilter ? compileWorkspaceGlob(globFilter) : null;
  const files: WalkedFile[] = [];

  const visit = async (
    dirAbs: string,
    dirRelPosix: string,
    inheritedRules: readonly GitIgnoreRule[],
  ): Promise<void> => {
    if (files.length >= MAX_SEARCH_FILES) return;
    let rules = inheritedRules;
    try {
      const gitignoreRaw = await readFile(path.join(dirAbs, ".gitignore"), "utf8");
      const extra: GitIgnoreRule[] = [];
      for (const line of gitignoreRaw.split(/\r?\n/)) {
        const compiled = compileGitIgnoreLine(line, dirRelPosix);
        if (compiled) extra.push(compiled);
      }
      if (extra.length > 0) {
        rules = [...inheritedRules, ...extra];
      }
    } catch {
      // No .gitignore in this directory.
    }

    let entries;
    try {
      entries = await readdir(dirAbs, { withFileTypes: true });
    } catch {
      return;
    }
    entries.sort((left, right) => (left.name < right.name ? -1 : left.name > right.name ? 1 : 0));

    for (const entry of entries) {
      if (files.length >= MAX_SEARCH_FILES) return;
      const name = entry.name;
      if (entry.isDirectory() && DEFAULT_IGNORED_DIRS.has(name)) {
        continue;
      }
      if (name === ".git") {
        continue;
      }
      const relPosix = dirRelPosix ? `${dirRelPosix}/${name}` : name;
      const absPath = path.join(dirAbs, name);

      if (entry.isSymbolicLink()) {
        // Never traverse symlinks outside the workspace root (and skip symlinked dirs to avoid loops).
        let targetReal: string;
        try {
          targetReal = await realpath(absPath);
        } catch {
          continue;
        }
        if (!isContainedPath(canonicalRoot, targetReal)) {
          continue;
        }
        const targetStat = await stat(targetReal).catch(() => null);
        if (!targetStat || !targetStat.isFile()) {
          continue;
        }
        if (isIgnoredByRules(relPosix, false, rules)) continue;
        if (globRegex && !globRegex.test(relPosix)) continue;
        if (targetStat.size > FAST_TOOLS_MAX_FILE_BYTES) continue;
        files.push({ relativePath: relPosix, absolutePath: targetReal, mode: targetStat.mode });
        continue;
      }

      if (entry.isDirectory()) {
        if (isIgnoredByRules(relPosix, true, rules)) continue;
        await visit(absPath, relPosix, rules);
        continue;
      }

      if (!entry.isFile()) continue;
      if (isIgnoredByRules(relPosix, false, rules)) continue;
      if (globRegex && !globRegex.test(relPosix)) continue;
      const fileStat = await stat(absPath).catch(() => null);
      if (!fileStat || fileStat.size > FAST_TOOLS_MAX_FILE_BYTES) continue;
      files.push({ relativePath: relPosix, absolutePath: absPath, mode: fileStat.mode });
    }
  };

  await visit(canonicalRoot, "", []);
  return { canonicalRoot, files };
}

function buildPatternRegex(pattern: string, regex: boolean, caseSensitive: boolean): RegExp {
  const source = regex ? pattern : escapeRegExp(pattern);
  const flags = caseSensitive ? "g" : "gi";
  try {
    return new RegExp(source, flags);
  } catch (cause) {
    throw new FastToolsError(
      "invalid_input",
      `Invalid search pattern: ${cause instanceof Error ? cause.message : String(cause)}`,
    );
  }
}

export function splitEditReplacementLines(
  content: string,
  mode: "replace" | "insert",
): string[] {
  if (content.length === 0) {
    return mode === "replace" ? [] : [""];
  }
  const normalized = content.replaceAll("\r\n", "\n");
  const trimmed = normalized.endsWith("\n") ? normalized.slice(0, -1) : normalized;
  return trimmed.split("\n");
}

function buildFreshWindow(
  lines: readonly string[],
  anchor: string,
  centerLine: number,
  reason: string,
): FastToolsAnchorWindow {
  if (lines.length === 0) {
    return { anchor, reason, startLine: 0, endLine: 0, lines: [] };
  }
  const clampedCenter = Math.max(1, Math.min(lines.length, centerLine));
  const startLine = Math.max(1, clampedCenter - STALE_WINDOW_RADIUS);
  const endLine = Math.min(lines.length, clampedCenter + STALE_WINDOW_RADIUS);
  const windowLines: string[] = [];
  for (let line = startLine; line <= endLine; line += 1) {
    windowLines.push(formatHashLine(line, lines[line - 1]!));
  }
  return { anchor, reason, startLine, endLine, lines: windowLines };
}

interface NormalizedLineOperation {
  readonly kind: "replace" | "insert_after" | "insert_before";
  readonly startLine: number;
  readonly endLine: number;
  readonly newLines: string[];
  readonly orderIndex: number;
}

function collectAnchorCheck(
  lines: readonly string[],
  anchor: string,
  allowZero: boolean,
): { readonly line: number; readonly window?: FastToolsAnchorWindow } {
  const parsed = parseAnchor(anchor);
  if (!parsed) {
    throw new FastToolsError(
      "invalid_input",
      `Malformed anchor "${anchor}". Expected "L#hh" (e.g. "42#a3").`,
    );
  }
  if (parsed.line === 0) {
    if (allowZero && parsed.hash === "00") {
      return { line: 0 };
    }
    return {
      line: 0,
      window: buildFreshWindow(lines, anchor, 1, 'Anchor "0#00" is only valid for `after` (prepend).'),
    };
  }
  if (parsed.line > lines.length) {
    return {
      line: parsed.line,
      window: buildFreshWindow(
        lines,
        anchor,
        lines.length,
        `Line ${parsed.line} is out of range (file has ${lines.length} lines).`,
      ),
    };
  }
  const actualHash = computeLineHash(lines[parsed.line - 1]!);
  if (actualHash !== parsed.hash) {
    return {
      line: parsed.line,
      window: buildFreshWindow(
        lines,
        anchor,
        parsed.line,
        `Anchor ${anchor} is stale (current hash at line ${parsed.line} is ${parsed.line}#${actualHash}).`,
      ),
    };
  }
  return { line: parsed.line };
}

function normalizeAndValidateEdits(
  lines: readonly string[],
  edits: readonly FastToolsLineEdit[],
): { readonly ops: NormalizedLineOperation[]; readonly staleWindows: FastToolsAnchorWindow[] } {
  const ops: NormalizedLineOperation[] = [];
  const staleWindows: FastToolsAnchorWindow[] = [];

  for (let i = 0; i < edits.length; i += 1) {
    const edit = edits[i]!;
    if ("start" in edit) {
      const startCheck = collectAnchorCheck(lines, edit.start, false);
      if (startCheck.window) staleWindows.push(startCheck.window);
      const endAnchor = edit.end ?? edit.start;
      const endCheck = collectAnchorCheck(lines, endAnchor, false);
      if (endCheck.window && endAnchor !== edit.start) {
        staleWindows.push(endCheck.window);
      }
      if (!startCheck.window && !endCheck.window) {
        if (endCheck.line < startCheck.line) {
          throw new FastToolsError(
            "invalid_input",
            `Edit #${i} has end line ${endCheck.line} before start line ${startCheck.line}.`,
          );
        }
        ops.push({
          kind: "replace",
          startLine: startCheck.line,
          endLine: endCheck.line,
          newLines: splitEditReplacementLines(edit.content, "replace"),
          orderIndex: i,
        });
      }
    } else if ("after" in edit) {
      const check = collectAnchorCheck(lines, edit.after, true);
      if (check.window) {
        staleWindows.push(check.window);
      } else {
        ops.push({
          kind: "insert_after",
          startLine: check.line,
          endLine: check.line,
          newLines: splitEditReplacementLines(edit.content, "insert"),
          orderIndex: i,
        });
      }
    } else if ("before" in edit) {
      const check = collectAnchorCheck(lines, edit.before, false);
      if (check.window) {
        staleWindows.push(check.window);
      } else {
        ops.push({
          kind: "insert_before",
          startLine: check.line,
          endLine: check.line,
          newLines: splitEditReplacementLines(edit.content, "insert"),
          orderIndex: i,
        });
      }
    }
  }

  return { ops, staleWindows };
}

function assertNonOverlappingOps(ops: readonly NormalizedLineOperation[]): void {
  const replaces = ops
    .filter((op) => op.kind === "replace")
    .toSorted((a, b) => a.startLine - b.startLine);
  for (let i = 1; i < replaces.length; i += 1) {
    const prev = replaces[i - 1]!;
    const curr = replaces[i]!;
    if (curr.startLine <= prev.endLine) {
      throw new FastToolsError(
        "invalid_input",
        `Overlapping line edits: [${prev.startLine}..${prev.endLine}] and [${curr.startLine}..${curr.endLine}].`,
      );
    }
  }
  for (const op of ops) {
    if (op.kind === "replace") continue;
    for (const rep of replaces) {
      if (op.kind === "insert_after" && op.startLine >= rep.startLine && op.startLine < rep.endLine) {
        throw new FastToolsError(
          "invalid_input",
          `Insert after line ${op.startLine} falls inside replaced range [${rep.startLine}..${rep.endLine}].`,
        );
      }
      if (op.kind === "insert_before" && op.startLine > rep.startLine && op.startLine <= rep.endLine) {
        throw new FastToolsError(
          "invalid_input",
          `Insert before line ${op.startLine} falls inside replaced range [${rep.startLine}..${rep.endLine}].`,
        );
      }
    }
  }
}

export function createTsFastToolsEngine(): FastToolsEngine {
  return {
    backend: "typescript",

    async read(request: FastToolsReadRequest): Promise<FastToolsReadResponse> {
      const { file, bytes, text } = await readWorkspaceTextFile(request.cwd, request.path);
      const etag = computeFileEtag(bytes);
      const split = splitFileText(text);
      const totalLines = split.lines.length;

      if (request.ifNoneMatch !== undefined && request.ifNoneMatch === etag) {
        return {
          unchanged: true,
          path: file.relativePath,
          etag,
          totalLines,
        };
      }

      if (request.mode === "outline") {
        const outline = extractOutline(file.relativePath, text, split.lines);
        return {
          unchanged: false,
          mode: "outline",
          path: file.relativePath,
          etag,
          totalLines,
          language: outline.language,
          imports: outline.imports,
          symbols: outline.symbols,
        };
      }

      if (request.mode === "symbol") {
        if (!request.symbol) {
          throw new FastToolsError("invalid_input", 'mode "symbol" requires a "symbol" name.');
        }
        const outline = extractOutline(file.relativePath, text, split.lines);
        const target =
          outline.symbols.find((sym) => sym.name === request.symbol) ??
          outline.symbols.find((sym) => sym.name.endsWith(`.${request.symbol}`));
        if (!target) {
          const available = outline.symbols
            .slice(0, 20)
            .map((sym) => sym.name)
            .join(", ");
          throw new FastToolsError(
            "symbol_not_found",
            `Symbol "${request.symbol}" not found in "${file.relativePath}".${available ? ` Available: ${available}` : ""}`,
          );
        }
        const cappedEnd = Math.min(target.endLine, target.startLine + FAST_TOOLS_MAX_READ_LINES - 1);
        const lines: string[] = [];
        for (let line = target.startLine; line <= cappedEnd; line += 1) {
          lines.push(formatHashLine(line, split.lines[line - 1]!));
        }
        return {
          unchanged: false,
          mode: "symbol",
          path: file.relativePath,
          etag,
          totalLines,
          startLine: target.startLine,
          endLine: cappedEnd,
          truncated: cappedEnd < target.endLine,
          lines,
          matchedSymbol: target,
        };
      }

      // mode === "lines"
      if (totalLines === 0) {
        return {
          unchanged: false,
          mode: "lines",
          path: file.relativePath,
          etag,
          totalLines: 0,
          startLine: 0,
          endLine: 0,
          truncated: false,
          lines: [],
        };
      }
      const startLine = Math.min(Math.max(1, request.start ?? 1), totalLines);
      const requestedEnd =
        request.end !== undefined
          ? Math.min(totalLines, Math.max(startLine, request.end))
          : Math.min(totalLines, startLine + FAST_TOOLS_DEFAULT_READ_LINES - 1);
      const cappedEnd = Math.min(requestedEnd, startLine + FAST_TOOLS_MAX_READ_LINES - 1);
      const lines: string[] = [];
      for (let line = startLine; line <= cappedEnd; line += 1) {
        lines.push(formatHashLine(line, split.lines[line - 1]!));
      }
      return {
        unchanged: false,
        mode: "lines",
        path: file.relativePath,
        etag,
        totalLines,
        startLine,
        endLine: cappedEnd,
        truncated: cappedEnd < totalLines,
        lines,
      };
    },

    async search(request: FastToolsSearchRequest): Promise<FastToolsSearchResponse> {
      const regex = buildPatternRegex(
        request.query,
        request.regex === true,
        request.caseSensitive !== false,
      );
      const context = Math.max(
        0,
        Math.min(FAST_TOOLS_MAX_SEARCH_CONTEXT, request.context ?? 0),
      );
      const limit = Math.max(
        1,
        Math.min(FAST_TOOLS_MAX_SEARCH_LIMIT, request.limit ?? FAST_TOOLS_DEFAULT_SEARCH_LIMIT),
      );

      const { files } = await walkWorkspaceFiles(request.cwd, request.glob);
      const matches: FastToolsSearchMatch[] = [];
      let totalMatches = 0;
      let filesSearched = 0;
      let truncated = false;

      for (const file of files) {
        let buffer: Buffer;
        try {
          buffer = await readFile(file.absolutePath);
        } catch {
          continue;
        }
        const bytes = new Uint8Array(buffer.buffer, buffer.byteOffset, buffer.byteLength);
        if (isLikelyBinaryBytes(bytes)) continue;
        filesSearched += 1;
        const split = splitFileText(buffer.toString("utf8"));
        for (let i = 0; i < split.lines.length; i += 1) {
          const lineText = split.lines[i]!;
          regex.lastIndex = 0;
          if (!regex.test(lineText)) continue;
          totalMatches += 1;
          if (matches.length < limit) {
            const lineNumber = i + 1;
            const before: string[] = [];
            const after: string[] = [];
            if (context > 0) {
              for (let b = Math.max(0, i - context); b < i; b += 1) {
                before.push(formatHashLine(b + 1, split.lines[b]!));
              }
              for (let a = i + 1; a <= Math.min(split.lines.length - 1, i + context); a += 1) {
                after.push(formatHashLine(a + 1, split.lines[a]!));
              }
            }
            matches.push({
              path: file.relativePath,
              line: lineNumber,
              hash: computeLineHash(lineText),
              text: lineText,
              ...(before.length > 0 ? { before } : {}),
              ...(after.length > 0 ? { after } : {}),
            });
          } else {
            truncated = true;
          }
        }
      }

      return {
        matches,
        totalMatches,
        truncated,
        filesSearched,
      };
    },

    async patchLines(request: FastToolsPatchLinesRequest): Promise<FastToolsPatchLinesResponse> {
      const { file, bytes, text } = await readWorkspaceTextFile(request.cwd, request.path);
      const currentEtag = computeFileEtag(bytes);
      const split = splitFileText(text);

      if (request.etag !== undefined && request.etag !== currentEtag) {
        const windows: FastToolsAnchorWindow[] = [];
        for (const edit of request.edits) {
          const anchor = "start" in edit ? edit.start : "after" in edit ? edit.after : edit.before;
          const parsed = parseAnchor(anchor);
          windows.push(
            buildFreshWindow(
              split.lines,
              anchor,
              parsed?.line ?? 1,
              `File ETag changed (expected ${request.etag}, current ${currentEtag}).`,
            ),
          );
        }
        return {
          ok: false,
          stale: true,
          path: file.relativePath,
          currentEtag,
          reason: `File "${file.relativePath}" changed on disk (ETag mismatch).`,
          windows,
        };
      }

      const { ops, staleWindows } = normalizeAndValidateEdits(split.lines, request.edits);
      if (staleWindows.length > 0) {
        return {
          ok: false,
          stale: true,
          path: file.relativePath,
          currentEtag,
          reason: `${staleWindows.length} anchor(s) did not match current file lines.`,
          windows: staleWindows,
        };
      }

      assertNonOverlappingOps(ops);

      // Sort bottom-to-top so splicing never shifts earlier line indices.
      // At the same line: insert_after runs first (highest position), then replace, then insert_before.
      const kindRank = (kind: NormalizedLineOperation["kind"]): number =>
        kind === "insert_after" ? 2 : kind === "replace" ? 1 : 0;

      const ordered = ops.toSorted((a, b) => {
        if (b.startLine !== a.startLine) return b.startLine - a.startLine;
        const rankDiff = kindRank(b.kind) - kindRank(a.kind);
        if (rankDiff !== 0) return rankDiff;
        return b.orderIndex - a.orderIndex;
      });

      const nextLines = [...split.lines];
      let linesAdded = 0;
      let linesRemoved = 0;

      for (const op of ordered) {
        if (op.kind === "replace") {
          const deleteCount = op.endLine - op.startLine + 1;
          nextLines.splice(op.startLine - 1, deleteCount, ...op.newLines);
          linesRemoved += deleteCount;
          linesAdded += op.newLines.length;
        } else if (op.kind === "insert_after") {
          nextLines.splice(op.startLine, 0, ...op.newLines);
          linesAdded += op.newLines.length;
        } else {
          nextLines.splice(op.startLine - 1, 0, ...op.newLines);
          linesAdded += op.newLines.length;
        }
      }

      const trailingNewline = split.lines.length === 0 ? nextLines.length > 0 : split.trailingNewline;
      const nextText = joinFileText({
        bom: split.bom,
        eol: split.eol,
        trailingNewline,
        lines: nextLines,
      });
      const nextBytes = new TextEncoder().encode(nextText);
      const newEtag = computeFileEtag(nextBytes);

      await writeWorkspaceFileAtomic(file.absolutePath, nextBytes, file.mode);
      const syntax = checkSyntaxTsFallback(file.relativePath, nextText);

      return {
        ok: true,
        path: file.relativePath,
        hunksApplied: ops.length,
        linesAdded,
        linesRemoved,
        previousEtag: currentEtag,
        newEtag,
        syntax,
      };
    },

    async replaceInFiles(
      request: FastToolsReplaceInFilesRequest,
    ): Promise<FastToolsReplaceInFilesResponse> {
      const dryRun = request.dryRun !== false;
      const isRegex = request.regex === true;
      const regex = buildPatternRegex(request.pattern, isRegex, request.caseSensitive !== false);
      const { files } = await walkWorkspaceFiles(request.cwd, request.glob);

      interface PlannedReplace {
        readonly relativePath: string;
        readonly absolutePath: string;
        readonly mode: number;
        readonly originalBytes: Uint8Array;
        readonly nextBytes: Uint8Array;
        readonly matches: number;
        readonly sample?: string;
      }

      const planned: PlannedReplace[] = [];
      let totalMatches = 0;

      for (const file of files) {
        let buffer: Buffer;
        try {
          buffer = await readFile(file.absolutePath);
        } catch {
          continue;
        }
        const originalBytes = new Uint8Array(buffer.buffer, buffer.byteOffset, buffer.byteLength);
        if (isLikelyBinaryBytes(originalBytes)) continue;
        const originalText = buffer.toString("utf8");

        regex.lastIndex = 0;
        let matchCount = 0;
        let firstMatchLine: string | undefined;
        let firstReplacedLine: string | undefined;

        const nextText = originalText.replace(regex, (...args) => {
          matchCount += 1;
          const offset = args[args.length - 2] as number;
          const replacement = isRegex
            ? String(args[0]).replace(
                new RegExp(regex.source, regex.flags.replace("g", "")),
                request.replacement,
              )
            : request.replacement;
          if (firstMatchLine === undefined) {
            const ls = originalText.lastIndexOf("\n", Math.max(0, offset - 1)) + 1;
            const le = originalText.indexOf("\n", offset);
            const rawLine = originalText.slice(ls, le < 0 ? originalText.length : le).replace(/\r$/, "");
            firstMatchLine = rawLine.trim();
            const relStart = offset - ls;
            const matchedStr = String(args[0]);
            firstReplacedLine = (
              rawLine.slice(0, relStart) +
              replacement +
              rawLine.slice(relStart + matchedStr.length)
            ).trim();
          }
          return replacement;
        });

        if (matchCount === 0) continue;
        totalMatches += matchCount;
        const sample =
          firstMatchLine !== undefined && firstReplacedLine !== undefined
            ? `- ${firstMatchLine.slice(0, 100)} => + ${firstReplacedLine.slice(0, 100)}`
            : undefined;
        planned.push({
          relativePath: file.relativePath,
          absolutePath: file.absolutePath,
          mode: file.mode,
          originalBytes,
          nextBytes: new TextEncoder().encode(nextText),
          matches: matchCount,
          ...(sample !== undefined ? { sample } : {}),
        });
      }

      const summaries: FastToolsReplaceFileSummary[] = planned.map((item) => ({
        path: item.relativePath,
        matches: item.matches,
        ...(item.sample !== undefined ? { sample: item.sample } : {}),
      }));

      if (planned.length > request.maxFiles) {
        return {
          ok: false,
          dryRun,
          reason: "max_files_exceeded",
          message: `Matched ${planned.length} files, exceeding maxFiles=${request.maxFiles}. Nothing was written.`,
          totalMatches,
          filesChanged: planned.length,
          maxFiles: request.maxFiles,
          ...(request.expectedMatches !== undefined
            ? { expectedMatches: request.expectedMatches }
            : {}),
          files: summaries.slice(0, 50),
        };
      }

      if (request.expectedMatches !== undefined && totalMatches !== request.expectedMatches) {
        return {
          ok: false,
          dryRun,
          reason: "expected_matches_mismatch",
          message: `Expected ${request.expectedMatches} matches, found ${totalMatches} across ${planned.length} file(s). Nothing was written.`,
          totalMatches,
          filesChanged: planned.length,
          maxFiles: request.maxFiles,
          expectedMatches: request.expectedMatches,
          files: summaries,
        };
      }

      if (dryRun) {
        return {
          ok: true,
          dryRun: true,
          totalMatches,
          filesChanged: planned.length,
          files: summaries,
        };
      }

      const written: PlannedReplace[] = [];
      try {
        for (const item of planned) {
          await writeWorkspaceFileAtomic(item.absolutePath, item.nextBytes, item.mode);
          written.push(item);
        }
      } catch (cause) {
        for (const item of written.toReversed()) {
          await writeWorkspaceFileAtomic(item.absolutePath, item.originalBytes, item.mode).catch(
            () => undefined,
          );
        }
        throw new FastToolsError(
          "write_failed",
          `Replace failed mid-way and was rolled back across ${written.length} file(s): ${cause instanceof Error ? cause.message : String(cause)}`,
        );
      }

      return {
        ok: true,
        dryRun: false,
        totalMatches,
        filesChanged: planned.length,
        files: summaries,
      };
    },

    async patchStructured(
      request: FastToolsPatchStructuredRequest,
    ): Promise<FastToolsPatchStructuredResponse> {
      const { file, bytes, text } = await readWorkspaceTextFile(request.cwd, request.path);
      const currentEtag = computeFileEtag(bytes);
      const format = detectStructuredFormat(file.relativePath, request.format);

      if (request.etag !== undefined && request.etag !== currentEtag) {
        return {
          ok: false,
          stale: true,
          path: file.relativePath,
          currentEtag,
          reason: `File "${file.relativePath}" changed on disk (expected ETag ${request.etag}, current ${currentEtag}).`,
        };
      }

      const { text: nextText, changes } = applyStructuredOps(text, format, request.ops);
      const nextBytes = new TextEncoder().encode(nextText);
      const newEtag = computeFileEtag(nextBytes);

      await writeWorkspaceFileAtomic(file.absolutePath, nextBytes, file.mode);

      return {
        ok: true,
        path: file.relativePath,
        format,
        previousEtag: currentEtag,
        newEtag,
        changes,
      };
    },

    async syntaxCheck(request: FastToolsSyntaxCheckRequest): Promise<FastToolsSyntaxResult> {
      const { file, text } = await readWorkspaceTextFile(request.cwd, request.path);
      return checkSyntaxTsFallback(file.relativePath, text);
    },
  };
}
