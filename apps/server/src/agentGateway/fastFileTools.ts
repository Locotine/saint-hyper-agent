// FILE: fastFileTools.ts
// Purpose: Exposes Saint's Fast Tools (hashline read/outline/symbol, ripgrep-style
//          search, anchor-based in-place patcher, multi-file atomic replace, and
//          format-preserving JSON/JSONC/TOML patcher) as Agent Gateway MCP tools.
// Layer: Agent gateway tools

import { readFile, realpath, stat } from "node:fs/promises";
import path from "node:path";

import {
  FAST_TOOLS_DEFAULT_REPO_MAP_BUDGET_TOKENS,
  FAST_TOOLS_MAX_EDITS_PER_PATCH,
  FAST_TOOLS_MAX_REPLACE_FILES,
  FAST_TOOLS_MAX_REPO_MAP_BUDGET_TOKENS,
  FAST_TOOLS_MAX_SEARCH_CONTEXT,
  FAST_TOOLS_MAX_SEARCH_LIMIT,
  FAST_TOOLS_MAX_STRUCTURED_OPS,
  type FastToolsLineEdit,
  type FastToolsReadMode,
  type FastToolsStructuredFormat,
  type FastToolsStructuredOp,
} from "@saint/contracts";
import { Effect } from "effect";

import type { EditorLanguageShape } from "../editor/Services/EditorLanguage.ts";
import {
  checkSyntaxTsFallback,
  diffNewDiagnostics,
  FastToolsError,
  filterCheckLog,
  isLspEligiblePath,
  normalizeFastWorkspacePath,
  snapshotFileDiagnostics,
  walkWorkspaceFiles,
  type CheckLogRunnerKind,
  type FastToolsEngine,
} from "../fastTools/index.ts";
import type { LedgerShape } from "../ledger/Services/Ledger.ts";
import { runProcess } from "../processRunner.ts";
import { isContainedPath, resolveRealPathWithinRoot } from "../workspace/realPathContainment.ts";
import { mcpToolResultError, mcpToolResultJson } from "./protocol.ts";
import { ToolInputError, errorText, readBooleanArg, readStringArg } from "./toolInput.ts";
import {
  READ_ONLY_TOOL_ANNOTATIONS,
  WRITE_TOOL_ANNOTATIONS,
  type ToolContext,
  type ToolEntry,
} from "./toolRuntime.ts";

export interface FastFileToolsInput {
  readonly engine: FastToolsEngine;
  readonly editorLanguage?: EditorLanguageShape | undefined;
  readonly ledger?: LedgerShape | undefined;
  readonly resolveWorkspaceRoot: (context: ToolContext) => Effect.Effect<string | null>;
}

// Keep Saint's fast file tools eagerly loaded in Claude Code instead of
// deferring them behind ToolSearch, so models immediately see hashline reads,
// in-place patchers, batching, and filtered check execution alongside native tools.
const FAST_FILE_TOOL_META = { "anthropic/alwaysLoad": true } as const;

const toToolError = (error: unknown) => {
  if (error instanceof ToolInputError) return error;
  if (error instanceof FastToolsError)
    return new ToolInputError(`[${error.code}] ${error.message}`);
  return new ToolInputError(errorText(error));
};

const readArgs = <A>(read: () => A): Effect.Effect<A, ToolInputError> =>
  Effect.try({ try: read, catch: toToolError });

const asToolResult = <A>(effect: Effect.Effect<A, unknown>) =>
  effect.pipe(
    Effect.map(mcpToolResultJson),
    Effect.catch((error) => Effect.succeed(mcpToolResultError(errorText(error)))),
  );

function readIntArg(
  args: Record<string, unknown>,
  name: string,
  options?: { readonly required?: boolean; readonly min?: number; readonly max?: number },
): number | undefined {
  const value = args[name];
  if (value === undefined || value === null) {
    if (options?.required) {
      throw new ToolInputError(`Missing required argument "${name}".`);
    }
    return undefined;
  }
  if (typeof value !== "number" || !Number.isInteger(value)) {
    throw new ToolInputError(`Argument "${name}" must be an integer.`);
  }
  if (options?.min !== undefined && value < options.min) {
    throw new ToolInputError(`Argument "${name}" must be >= ${options.min}.`);
  }
  if (options?.max !== undefined && value > options.max) {
    throw new ToolInputError(`Argument "${name}" must be <= ${options.max}.`);
  }
  return value;
}

function parseLineEditsArg(args: Record<string, unknown>): FastToolsLineEdit[] {
  const raw = args.edits;
  if (!Array.isArray(raw) || raw.length === 0 || raw.length > FAST_TOOLS_MAX_EDITS_PER_PATCH) {
    throw new ToolInputError(
      `Argument "edits" must be a non-empty array of at most ${FAST_TOOLS_MAX_EDITS_PER_PATCH} edits.`,
    );
  }
  return raw.map((item, index) => {
    if (!item || typeof item !== "object" || Array.isArray(item)) {
      throw new ToolInputError(`Argument "edits[${index}]" must be an object.`);
    }
    const record = item as Record<string, unknown>;
    if (typeof record.content !== "string") {
      throw new ToolInputError(`Argument "edits[${index}].content" must be a string.`);
    }
    const hasStart = typeof record.start === "string" && record.start.trim().length > 0;
    const hasAfter = typeof record.after === "string" && record.after.trim().length > 0;
    const hasBefore = typeof record.before === "string" && record.before.trim().length > 0;
    const modes = Number(hasStart) + Number(hasAfter) + Number(hasBefore);
    if (modes !== 1) {
      throw new ToolInputError(
        `Argument "edits[${index}]" must specify exactly one of "start" (replace), "after" (insert after), or "before" (insert before).`,
      );
    }
    if (hasStart) {
      const end =
        typeof record.end === "string" && record.end.trim().length > 0
          ? record.end.trim()
          : undefined;
      return {
        start: (record.start as string).trim(),
        ...(end !== undefined ? { end } : {}),
        content: record.content,
      };
    }
    if (hasAfter) {
      return {
        after: (record.after as string).trim(),
        content: record.content,
      };
    }
    return {
      before: (record.before as string).trim(),
      content: record.content,
    };
  });
}

function parseStructuredOpsArg(args: Record<string, unknown>): FastToolsStructuredOp[] {
  const raw = args.ops;
  if (!Array.isArray(raw) || raw.length === 0 || raw.length > FAST_TOOLS_MAX_STRUCTURED_OPS) {
    throw new ToolInputError(
      `Argument "ops" must be a non-empty array of at most ${FAST_TOOLS_MAX_STRUCTURED_OPS} operations.`,
    );
  }
  return raw.map((item, index) => {
    if (!item || typeof item !== "object" || Array.isArray(item)) {
      throw new ToolInputError(`Argument "ops[${index}]" must be an object.`);
    }
    const record = item as Record<string, unknown>;
    const op = record.op;
    if (op !== "set" && op !== "remove") {
      throw new ToolInputError(`Argument "ops[${index}].op" must be "set" or "remove".`);
    }
    if (typeof record.pointer !== "string") {
      throw new ToolInputError(`Argument "ops[${index}].pointer" must be a JSON Pointer string.`);
    }
    if (op === "set" && !Object.prototype.hasOwnProperty.call(record, "value")) {
      throw new ToolInputError(`Argument "ops[${index}].value" is required for op "set".`);
    }
    return {
      op,
      pointer: record.pointer,
      ...(op === "set" ? { value: record.value } : {}),
    };
  });
}

function lspClientId(context: ToolContext): string {
  return `gateway-fast:${context.callerThreadId}`;
}

const MAX_CACHED_THREADS = 64;
const MAX_CACHED_FILES_PER_THREAD = 64;
const MAX_CACHED_FILE_CHARS = 256 * 1024;
const DELTA_MIN_FILE_LINES = 12;
const DELTA_CONTEXT_LINES = 2;

interface ThreadReadSnapshot {
  readonly etag: string;
  readonly totalLines: number;
  readonly lines: ReadonlyArray<string> | null;
}

function stripAnchorPrefix(anchoredLine: string): string {
  const sep = anchoredLine.indexOf("|");
  return sep >= 0 ? anchoredLine.slice(sep + 1) : anchoredLine;
}

/**
 * Compute a compact line-level delta between two full-file anchored reads.
 * Preserves fresh `L#hh|code` anchors on every changed/context line so the
 * caller can immediately patch without re-reading the file.
 * Returns null if the delta is not meaningfully smaller than the full file.
 */
function computeAnchoredDelta(
  prevLines: ReadonlyArray<string>,
  nextLines: ReadonlyArray<string>,
): { readonly content: string; readonly changedLines: number } | null {
  if (nextLines.length < DELTA_MIN_FILE_LINES) return null;

  const prevRaw = prevLines.map(stripAnchorPrefix);
  const nextRaw = nextLines.map(stripAnchorPrefix);

  // Fast trim of identical prefix and suffix.
  let prefix = 0;
  const minLen = Math.min(prevRaw.length, nextRaw.length);
  while (prefix < minLen && prevRaw[prefix] === nextRaw[prefix]) {
    prefix += 1;
  }
  let suffix = 0;
  while (
    suffix < prevRaw.length - prefix &&
    suffix < nextRaw.length - prefix &&
    prevRaw[prevRaw.length - 1 - suffix] === nextRaw[nextRaw.length - 1 - suffix]
  ) {
    suffix += 1;
  }

  const oldMidEnd = prevRaw.length - suffix;
  const newMidEnd = nextRaw.length - suffix;
  if (prefix === oldMidEnd && prefix === newMidEnd) return null;

  // Build changed line flags within the modified middle region by matching equal lines greedily
  // (using a bounded lookahead so O(N) stays sub-millisecond even on large files).
  const changedNewIndices = new Set<number>();
  const removedBeforeNew = new Map<number, string[]>();
  let oi = prefix;
  let ni = prefix;
  const LOOKAHEAD = 16;

  while (oi < oldMidEnd || ni < newMidEnd) {
    if (oi < oldMidEnd && ni < newMidEnd && prevRaw[oi] === nextRaw[ni]) {
      oi += 1;
      ni += 1;
      continue;
    }
    let matched = false;
    for (let dist = 1; dist <= LOOKAHEAD && !matched; dist += 1) {
      if (ni + dist < newMidEnd && oi < oldMidEnd && prevRaw[oi] === nextRaw[ni + dist]) {
        for (let k = 0; k < dist; k += 1) changedNewIndices.add(ni + k);
        ni += dist;
        matched = true;
      } else if (oi + dist < oldMidEnd && ni < newMidEnd && prevRaw[oi + dist] === nextRaw[ni]) {
        const list = removedBeforeNew.get(ni) ?? [];
        for (let k = 0; k < dist; k += 1) list.push(prevRaw[oi + k]!);
        removedBeforeNew.set(ni, list);
        oi += dist;
        matched = true;
      }
    }
    if (!matched) {
      if (oi < oldMidEnd) {
        const list = removedBeforeNew.get(ni) ?? [];
        list.push(prevRaw[oi]!);
        removedBeforeNew.set(ni, list);
        oi += 1;
      }
      if (ni < newMidEnd) {
        changedNewIndices.add(ni);
        ni += 1;
      }
    }
  }

  const included = new Set<number>();
  for (const idx of changedNewIndices) {
    for (
      let k = Math.max(0, idx - DELTA_CONTEXT_LINES);
      k <= Math.min(nextLines.length - 1, idx + DELTA_CONTEXT_LINES);
      k += 1
    ) {
      included.add(k);
    }
  }
  for (const anchorIdx of removedBeforeNew.keys()) {
    for (
      let k = Math.max(0, anchorIdx - DELTA_CONTEXT_LINES);
      k <= Math.min(nextLines.length - 1, anchorIdx + DELTA_CONTEXT_LINES - 1);
      k += 1
    ) {
      included.add(k);
    }
  }

  const sortedIndices = [...included].sort((a, b) => a - b);
  const outLines: string[] = [];
  let prevIdx = -2;
  for (const idx of sortedIndices) {
    if (prevIdx >= 0 && idx > prevIdx + 1) {
      outLines.push(`... (${idx - prevIdx - 1} unchanged lines omitted) ...`);
    } else if (prevIdx === -2 && idx > 0) {
      outLines.push(`... (${idx} unchanged lines omitted) ...`);
    }
    const removed = removedBeforeNew.get(idx);
    if (removed) {
      for (const delLine of removed) {
        outLines.push(`- ${delLine}`);
      }
    }
    outLines.push(nextLines[idx]!);
    prevIdx = idx;
  }
  const trailingRemoved = removedBeforeNew.get(nextLines.length);
  if (trailingRemoved) {
    for (const delLine of trailingRemoved) {
      outLines.push(`- ${delLine}`);
    }
  }
  if (prevIdx >= 0 && prevIdx < nextLines.length - 1) {
    outLines.push(`... (${nextLines.length - 1 - prevIdx} unchanged lines omitted) ...`);
  }

  if (outLines.length === 0 || outLines.length >= Math.floor(nextLines.length * 0.7)) {
    return null;
  }

  const removedCount = [...removedBeforeNew.values()].reduce((acc, list) => acc + list.length, 0);
  return {
    content: outLines.join("\n"),
    changedLines: changedNewIndices.size + removedCount,
  };
}

function levenshteinDistance(a: string, b: string): number {
  const m = a.length;
  const n = b.length;
  if (m === 0) return n;
  if (n === 0) return m;
  let prev = Array.from({ length: n + 1 }, (_, i) => i);
  let curr = new Array<number>(n + 1).fill(0);
  for (let i = 1; i <= m; i += 1) {
    curr[0] = i;
    const ca = a.charCodeAt(i - 1);
    for (let j = 1; j <= n; j += 1) {
      const cost = ca === b.charCodeAt(j - 1) ? 0 : 1;
      curr[j] = Math.min(prev[j]! + 1, curr[j - 1]! + 1, prev[j - 1]! + cost);
    }
    const swap = prev;
    prev = curr;
    curr = swap;
  }
  return prev[n]!;
}

async function suggestClosestWorkspacePaths(
  cwd: string,
  requestedPath: string,
  limit = 5,
): Promise<string[]> {
  try {
    const { files } = await walkWorkspaceFiles(cwd);
    const reqNorm = requestedPath.replaceAll("\\", "/").toLowerCase();
    const reqBase = path.posix.basename(reqNorm);
    const reqStem = reqBase.replace(/\.[^.]+$/, "");
    const scored: Array<{ readonly relPath: string; readonly score: number }> = [];
    const maxScan = Math.min(files.length, 2_000);

    for (let i = 0; i < maxScan; i += 1) {
      const rel = files[i]!.relativePath;
      const lower = rel.toLowerCase();
      const base = path.posix.basename(lower);
      const stem = base.replace(/\.[^.]+$/, "");

      let score = 0;
      if (base === reqBase) {
        score = 100;
      } else if (stem === reqStem && reqStem.length >= 2) {
        score = 85;
      } else if (base.includes(reqStem) || reqBase.includes(stem)) {
        if (Math.min(base.length, reqBase.length) >= 3) {
          score = 65;
        }
      }

      if (score === 0 && Math.abs(base.length - reqBase.length) <= 4) {
        const dist = levenshteinDistance(base, reqBase);
        const maxBase = Math.max(base.length, reqBase.length);
        if (maxBase > 0 && dist <= Math.max(2, Math.floor(maxBase * 0.4))) {
          score = Math.round((1 - dist / maxBase) * 70);
        }
      }

      if (score === 0 && lower.endsWith(reqNorm)) {
        score = 80;
      }

      if (score > 0) {
        // Tie-break by full-path proximity
        const fullDist = levenshteinDistance(lower, reqNorm);
        const tieBreak = Math.max(0, 10 - Math.min(10, Math.floor(fullDist / 4)));
        scored.push({ relPath: rel, score: score + tieBreak * 0.1 });
      }
    }

    scored.sort((a, b) => b.score - a.score || a.relPath.localeCompare(b.relPath));
    return scored.slice(0, limit).map((item) => item.relPath);
  } catch {
    return [];
  }
}

function parseFocusPathsArg(args: Record<string, unknown>): string[] | undefined {
  const raw = args.focusPaths;
  if (raw === undefined || raw === null) return undefined;
  if (!Array.isArray(raw) || raw.length > 20) {
    throw new ToolInputError('Argument "focusPaths" must be an array of at most 20 strings.');
  }
  return raw.map((item, index) => {
    if (typeof item !== "string" || item.trim().length === 0) {
      throw new ToolInputError(`Argument "focusPaths[${index}]" must be a non-empty string.`);
    }
    return normalizeFastWorkspacePath(item);
  });
}

export function makeAgentGatewayFastFileTools(input: FastFileToolsInput): ReadonlyArray<ToolEntry> {
  const { engine, editorLanguage, ledger, resolveWorkspaceRoot } = input;
  const threadReadCache = new Map<string, Map<string, ThreadReadSnapshot>>();

  const getThreadFileCache = (threadId: string): Map<string, ThreadReadSnapshot> => {
    let cache = threadReadCache.get(threadId);
    if (cache) {
      // Touch LRU position
      threadReadCache.delete(threadId);
      threadReadCache.set(threadId, cache);
      return cache;
    }
    cache = new Map<string, ThreadReadSnapshot>();
    threadReadCache.set(threadId, cache);
    if (threadReadCache.size > MAX_CACHED_THREADS) {
      const oldest = threadReadCache.keys().next().value;
      if (oldest !== undefined) threadReadCache.delete(oldest);
    }
    return cache;
  };

  const setThreadReadSnapshot = (
    threadId: string,
    cacheKey: string,
    snapshot: ThreadReadSnapshot,
  ): void => {
    const cache = getThreadFileCache(threadId);
    cache.delete(cacheKey);
    cache.set(cacheKey, snapshot);
    if (cache.size > MAX_CACHED_FILES_PER_THREAD) {
      const oldest = cache.keys().next().value;
      if (oldest !== undefined) cache.delete(oldest);
    }
  };

  const requireWorkspaceCwd = (context: ToolContext): Effect.Effect<string, ToolInputError> =>
    resolveWorkspaceRoot(context).pipe(
      Effect.flatMap((cwd) =>
        cwd
          ? Effect.succeed(cwd)
          : Effect.fail(new ToolInputError("This thread has no workspace directory.")),
      ),
    );

  const repoMapTool: ToolEntry = {
    requiredCapability: "thread:read",
    definition: {
      name: "saint_repo_map",
      description:
        "Build a compact PageRank-ranked repository symbol map (file paths + top symbol signatures and line numbers) fitting within a token budget. Use this first to orient in a workspace instead of listing directories or reading many files.",
      inputSchema: {
        type: "object",
        properties: {
          glob: {
            type: "string",
            description: 'Optional workspace-relative glob filter (e.g. "src/**/*.ts").',
          },
          focusPaths: {
            type: "array",
            maxItems: 20,
            items: { type: "string" },
            description:
              "Optional workspace-relative file paths to prioritize (5x PageRank personalization boost).",
          },
          budgetTokens: {
            type: "integer",
            minimum: 200,
            maximum: FAST_TOOLS_MAX_REPO_MAP_BUDGET_TOKENS,
            description: `Token budget for the rendered map (default: ${FAST_TOOLS_DEFAULT_REPO_MAP_BUDGET_TOKENS}, max: ${FAST_TOOLS_MAX_REPO_MAP_BUDGET_TOKENS}).`,
          },
        },
        additionalProperties: false,
      },
      annotations: { title: "Repository symbol map", ...READ_ONLY_TOOL_ANNOTATIONS },
      _meta: FAST_FILE_TOOL_META,
    },
    handler: (args, context) =>
      asToolResult(
        Effect.gen(function* () {
          const parsed = yield* readArgs(() => {
            const glob = readStringArg(args, "glob");
            const focusPaths = parseFocusPathsArg(args);
            const budgetTokens = readIntArg(args, "budgetTokens", {
              min: 200,
              max: FAST_TOOLS_MAX_REPO_MAP_BUDGET_TOKENS,
            });
            return { glob, focusPaths, budgetTokens };
          });
          const cwd = yield* requireWorkspaceCwd(context);
          return yield* Effect.tryPromise({
            try: () =>
              engine.repoMap({
                cwd,
                ...(parsed.glob !== undefined ? { glob: parsed.glob } : {}),
                ...(parsed.focusPaths !== undefined ? { focusPaths: parsed.focusPaths } : {}),
                ...(parsed.budgetTokens !== undefined ? { budgetTokens: parsed.budgetTokens } : {}),
              }),
            catch: toToolError,
          });
        }),
      ),
  };

  const codeRead: ToolEntry = {
    requiredCapability: "thread:read",
    definition: {
      name: "saint_code_read",
      description:
        "Fast workspace-confined code reader returning etag and hash-anchored lines (L#hh|code) ready for saint_patch_lines. Use mode:'outline' for imports + symbol signatures/spans, mode:'symbol' for one named symbol, or mode:'lines' for a bounded line range. Automatic per-thread delta re-read returns unchanged:true or compact anchored hunks when re-reading a file already read in this thread (pass full:true to force full content).",
      inputSchema: {
        type: "object",
        properties: {
          path: { type: "string", description: "Workspace-relative file path." },
          mode: {
            type: "string",
            enum: ["lines", "outline", "symbol"],
            description: "Read mode (default: lines).",
          },
          start: { type: "integer", minimum: 1, description: "1-based start line (mode: lines)." },
          end: { type: "integer", minimum: 1, description: "1-based end line (mode: lines)." },
          symbol: {
            type: "string",
            description: "Symbol name or Class.method (required for mode: symbol).",
          },
          ifNoneMatch: {
            type: "string",
            description: "Previous etag; returns unchanged:true when the file has not changed.",
          },
          full: {
            type: "boolean",
            description:
              "Force full content instead of automatic unchanged/delta summary on repeat full-file reads (default: false).",
          },
        },
        required: ["path"],
        additionalProperties: false,
      },
      annotations: { title: "Fast code read", ...READ_ONLY_TOOL_ANNOTATIONS },
      _meta: FAST_FILE_TOOL_META,
    },
    handler: (args, context) =>
      asToolResult(
        Effect.gen(function* () {
          const parsed = yield* readArgs(() => {
            const relPath = normalizeFastWorkspacePath(
              readStringArg(args, "path", { required: true })!,
            );
            const rawMode = readStringArg(args, "mode") ?? "lines";
            if (rawMode !== "lines" && rawMode !== "outline" && rawMode !== "symbol") {
              throw new ToolInputError('Argument "mode" must be "lines", "outline", or "symbol".');
            }
            const mode: FastToolsReadMode = rawMode;
            const start = readIntArg(args, "start", { min: 1 });
            const end = readIntArg(args, "end", { min: 1 });
            const symbol = readStringArg(args, "symbol", { required: mode === "symbol" });
            const ifNoneMatch = readStringArg(args, "ifNoneMatch");
            const full = readBooleanArg(args, "full") === true;
            return { path: relPath, mode, start, end, symbol, ifNoneMatch, full };
          });
          const cwd = yield* requireWorkspaceCwd(context);
          const autoDeltaEligible =
            parsed.mode === "lines" &&
            parsed.start === undefined &&
            parsed.end === undefined &&
            parsed.ifNoneMatch === undefined &&
            !parsed.full;
          const cacheKey = `${cwd}\0${parsed.path}`;
          const prevSnapshot = autoDeltaEligible
            ? threadReadCache.get(context.callerThreadId)?.get(cacheKey)
            : undefined;

          const result = yield* Effect.tryPromise({
            try: async () => {
              try {
                return await engine.read({
                  cwd,
                  path: parsed.path,
                  mode: parsed.mode,
                  ...(parsed.start !== undefined ? { start: parsed.start } : {}),
                  ...(parsed.end !== undefined ? { end: parsed.end } : {}),
                  ...(parsed.symbol !== undefined ? { symbol: parsed.symbol } : {}),
                  ...(parsed.ifNoneMatch !== undefined
                    ? { ifNoneMatch: parsed.ifNoneMatch }
                    : prevSnapshot !== undefined
                      ? { ifNoneMatch: prevSnapshot.etag }
                      : {}),
                });
              } catch (err) {
                if (err instanceof FastToolsError && err.code === "not_found") {
                  const suggestions = await suggestClosestWorkspacePaths(cwd, parsed.path);
                  if (suggestions.length > 0) {
                    throw new FastToolsError(
                      "not_found",
                      `${err.message} Did you mean: ${suggestions.join(", ")}?`,
                    );
                  }
                }
                throw err;
              }
            },
            catch: toToolError,
          });
          if (result.unchanged) {
            return {
              unchanged: true,
              path: result.path,
              etag: result.etag,
              totalLines: result.totalLines,
              ...(prevSnapshot !== undefined && parsed.ifNoneMatch === undefined
                ? {
                    note: "Unchanged since previous read in this thread. Pass full:true to re-read full content.",
                  }
                : {}),
            };
          }
          if (result.mode === "outline") {
            return {
              path: result.path,
              etag: result.etag,
              totalLines: result.totalLines,
              language: result.language,
              imports: result.imports,
              symbols: result.symbols,
            };
          }

          if (parsed.mode === "lines" && parsed.start === undefined && parsed.end === undefined) {
            const fullTextChars = result.lines.reduce((acc, line) => acc + line.length + 1, 0);
            const canStoreLines =
              !result.truncated &&
              result.startLine === 1 &&
              result.endLine === result.totalLines &&
              fullTextChars <= MAX_CACHED_FILE_CHARS;
            const nextSnapshot: ThreadReadSnapshot = {
              etag: result.etag,
              totalLines: result.totalLines,
              lines: canStoreLines ? result.lines : null,
            };
            setThreadReadSnapshot(context.callerThreadId, cacheKey, nextSnapshot);

            if (autoDeltaEligible && prevSnapshot?.lines && canStoreLines) {
              const delta = computeAnchoredDelta(prevSnapshot.lines, result.lines);
              if (delta) {
                return {
                  path: result.path,
                  etag: result.etag,
                  totalLines: result.totalLines,
                  delta: true,
                  changedLines: delta.changedLines,
                  content: delta.content,
                };
              }
            }
          }

          return {
            path: result.path,
            etag: result.etag,
            totalLines: result.totalLines,
            startLine: result.startLine,
            endLine: result.endLine,
            truncated: result.truncated,
            ...(result.matchedSymbol ? { symbol: result.matchedSymbol } : {}),
            content: result.lines.join("\n"),
          };
        }),
      ),
  };

  const codeSearch: ToolEntry = {
    requiredCapability: "thread:read",
    definition: {
      name: "saint_code_search",
      description:
        "Fast gitignore-aware workspace text/regex search returning hash-anchored matches (path:line#hh|text) ready for saint_code_read or saint_patch_lines.",
      inputSchema: {
        type: "object",
        properties: {
          query: { type: "string", description: "Literal substring or regex pattern to find." },
          regex: {
            type: "boolean",
            description: "Interpret query as a regular expression (default: false).",
          },
          caseSensitive: { type: "boolean", description: "Case-sensitive search (default: true)." },
          glob: {
            type: "string",
            description:
              'Optional workspace-relative glob filter (e.g. "apps/server/src/**/*.ts").',
          },
          context: {
            type: "integer",
            minimum: 0,
            maximum: FAST_TOOLS_MAX_SEARCH_CONTEXT,
            description: "Context lines before/after each match (0-3, default: 0).",
          },
          limit: {
            type: "integer",
            minimum: 1,
            maximum: FAST_TOOLS_MAX_SEARCH_LIMIT,
            description: "Maximum matches to return (1-200, default: 50).",
          },
        },
        required: ["query"],
        additionalProperties: false,
      },
      annotations: { title: "Fast code search", ...READ_ONLY_TOOL_ANNOTATIONS },
      _meta: FAST_FILE_TOOL_META,
    },
    handler: (args, context) =>
      asToolResult(
        Effect.gen(function* () {
          const parsed = yield* readArgs(() => {
            const query = readStringArg(args, "query", { required: true })!;
            const regex = readBooleanArg(args, "regex");
            const caseSensitive = readBooleanArg(args, "caseSensitive");
            const glob = readStringArg(args, "glob");
            const contextLines = readIntArg(args, "context", {
              min: 0,
              max: FAST_TOOLS_MAX_SEARCH_CONTEXT,
            });
            const limit = readIntArg(args, "limit", {
              min: 1,
              max: FAST_TOOLS_MAX_SEARCH_LIMIT,
            });
            return { query, regex, caseSensitive, glob, context: contextLines, limit };
          });
          const cwd = yield* requireWorkspaceCwd(context);
          const result = yield* Effect.tryPromise({
            try: () =>
              engine.search({
                cwd,
                query: parsed.query,
                ...(parsed.regex !== undefined ? { regex: parsed.regex } : {}),
                ...(parsed.caseSensitive !== undefined
                  ? { caseSensitive: parsed.caseSensitive }
                  : {}),
                ...(parsed.glob !== undefined ? { glob: parsed.glob } : {}),
                ...(parsed.context !== undefined ? { context: parsed.context } : {}),
                ...(parsed.limit !== undefined ? { limit: parsed.limit } : {}),
              }),
            catch: toToolError,
          });
          const formatted = result.matches.map((match) => {
            const headline = `${match.path}:${match.line}#${match.hash}|${match.text}`;
            if (!match.before?.length && !match.after?.length) {
              return headline;
            }
            return {
              match: headline,
              ...(match.before?.length ? { before: match.before } : {}),
              ...(match.after?.length ? { after: match.after } : {}),
            };
          });
          return {
            totalMatches: result.totalMatches,
            truncated: result.truncated,
            filesSearched: result.filesSearched,
            matches: formatted,
          };
        }),
      ),
  };

  const patchLines: ToolEntry = {
    requiredCapability: "workspace:write",
    requiresActiveTurn: true,
    definition: {
      name: "saint_patch_lines",
      description:
        "In-place line patcher using hash anchors (L#hh from saint_code_read/saint_code_search) so you write only new content without retyping oldText. Applies multi-hunk edits atomically preserving EOL/BOM, checks syntax and new TS/JS diagnostics, and returns fresh ±5-line windows if any anchor is stale. Full-access threads only.",
      inputSchema: {
        type: "object",
        properties: {
          path: { type: "string", description: "Workspace-relative file path." },
          etag: {
            type: "string",
            description: "Optional etag from saint_code_read for optimistic locking.",
          },
          verify: {
            type: "boolean",
            description:
              "Run post-patch syntax + incremental TS/JS diagnostics check (default: true).",
          },
          edits: {
            type: "array",
            minItems: 1,
            maxItems: FAST_TOOLS_MAX_EDITS_PER_PATCH,
            description:
              'Non-overlapping edits. Each edit has content plus one of: start (and optional end) to replace lines, after ("L#hh" or "0#00" to prepend), or before ("L#hh"). Empty content on replace deletes the range.',
            items: {
              type: "object",
              properties: {
                start: { type: "string", description: 'Start anchor "L#hh" to replace.' },
                end: {
                  type: "string",
                  description: 'Optional inclusive end anchor "L#hh" (defaults to start).',
                },
                after: {
                  type: "string",
                  description: 'Insert after anchor "L#hh" ("0#00" prepends to line 1).',
                },
                before: { type: "string", description: 'Insert before anchor "L#hh".' },
                content: { type: "string", description: "Replacement or inserted lines." },
              },
              required: ["content"],
              additionalProperties: false,
            },
          },
        },
        required: ["path", "edits"],
        additionalProperties: false,
      },
      annotations: { title: "Patch lines by anchor", ...WRITE_TOOL_ANNOTATIONS },
      _meta: FAST_FILE_TOOL_META,
    },
    handler: (args, context) =>
      asToolResult(
        Effect.gen(function* () {
          const parsed = yield* readArgs(() => {
            const relPath = normalizeFastWorkspacePath(
              readStringArg(args, "path", { required: true })!,
            );
            const etag = readStringArg(args, "etag");
            const verify = readBooleanArg(args, "verify") !== false;
            const edits = parseLineEditsArg(args);
            return { path: relPath, etag, verify, edits };
          });
          const cwd = yield* requireWorkspaceCwd(context);
          const shouldVerifyLsp =
            parsed.verify && editorLanguage !== undefined && isLspEligiblePath(parsed.path);
          const beforeDiags = shouldVerifyLsp
            ? yield* Effect.promise(() =>
                snapshotFileDiagnostics({
                  editorLanguage,
                  clientId: lspClientId(context),
                  cwd,
                  relativePath: parsed.path,
                }),
              )
            : [];

          const result = yield* Effect.tryPromise({
            try: () =>
              engine.patchLines({
                cwd,
                path: parsed.path,
                ...(parsed.etag !== undefined ? { etag: parsed.etag } : {}),
                edits: parsed.edits,
              }),
            catch: toToolError,
          });

          if (!result.ok) {
            return result;
          }

          let syntax = result.syntax;
          if (parsed.verify && isLspEligiblePath(parsed.path) && syntax.ok) {
            const updatedText = yield* Effect.tryPromise({
              try: () => readFile(path.resolve(cwd, parsed.path), "utf8"),
              catch: toToolError,
            }).pipe(Effect.catch(() => Effect.succeed(null)));
            if (updatedText !== null) {
              syntax = checkSyntaxTsFallback(parsed.path, updatedText);
            }
          }

          const newDiagnostics = shouldVerifyLsp
            ? diffNewDiagnostics(
                beforeDiags,
                yield* Effect.promise(() =>
                  snapshotFileDiagnostics({
                    editorLanguage,
                    clientId: lspClientId(context),
                    cwd,
                    relativePath: parsed.path,
                  }),
                ),
              )
            : [];

          return {
            ok: true,
            path: result.path,
            hunks: result.hunksApplied,
            linesAdded: result.linesAdded,
            linesRemoved: result.linesRemoved,
            newEtag: result.newEtag,
            syntax,
            ...(shouldVerifyLsp ? { newDiagnostics } : {}),
          };
        }),
      ),
  };

  const replaceInFiles: ToolEntry = {
    requiredCapability: "workspace:write",
    requiresActiveTurn: true,
    definition: {
      name: "saint_replace_in_files",
      description:
        "Atomic multi-file literal/regex search-and-replace across the workspace (gitignore-aware) with mandatory maxFiles guard, optional expectedMatches check, and full rollback on write error. Defaults to dryRun:true so you preview counts before writing (pass dryRun:false to apply). Full-access threads only.",
      inputSchema: {
        type: "object",
        properties: {
          pattern: {
            type: "string",
            description: "Literal substring or regex pattern to replace.",
          },
          replacement: { type: "string", description: "Replacement text." },
          regex: { type: "boolean", description: "Interpret pattern as regex (default: false)." },
          caseSensitive: {
            type: "boolean",
            description: "Case-sensitive matching (default: true).",
          },
          glob: {
            type: "string",
            description:
              'Optional workspace-relative glob filter (e.g. "apps/server/src/**/*.ts").',
          },
          maxFiles: {
            type: "integer",
            minimum: 1,
            maximum: FAST_TOOLS_MAX_REPLACE_FILES,
            description: "Required safety ceiling on modified files; rejects if exceeded.",
          },
          expectedMatches: {
            type: "integer",
            minimum: 0,
            description:
              "Optional exact match count assertion; rejects without writing if different.",
          },
          dryRun: {
            type: "boolean",
            description: "Preview affected files and counts without writing (default: true).",
          },
        },
        required: ["pattern", "replacement", "maxFiles"],
        additionalProperties: false,
      },
      annotations: { title: "Replace across files", ...WRITE_TOOL_ANNOTATIONS },
      _meta: FAST_FILE_TOOL_META,
    },
    handler: (args, context) =>
      asToolResult(
        Effect.gen(function* () {
          const parsed = yield* readArgs(() => {
            const pattern = readStringArg(args, "pattern", { required: true })!;
            const rawReplacement = args.replacement;
            if (typeof rawReplacement !== "string") {
              throw new ToolInputError('Argument "replacement" must be a string.');
            }
            const regex = readBooleanArg(args, "regex");
            const caseSensitive = readBooleanArg(args, "caseSensitive");
            const glob = readStringArg(args, "glob");
            const maxFiles = readIntArg(args, "maxFiles", {
              required: true,
              min: 1,
              max: FAST_TOOLS_MAX_REPLACE_FILES,
            })!;
            const expectedMatches = readIntArg(args, "expectedMatches", { min: 0 });
            const dryRun = readBooleanArg(args, "dryRun");
            return {
              pattern,
              replacement: rawReplacement,
              regex,
              caseSensitive,
              glob,
              maxFiles,
              expectedMatches,
              dryRun,
            };
          });
          const cwd = yield* requireWorkspaceCwd(context);
          return yield* Effect.tryPromise({
            try: () =>
              engine.replaceInFiles({
                cwd,
                pattern: parsed.pattern,
                replacement: parsed.replacement,
                maxFiles: parsed.maxFiles,
                ...(parsed.regex !== undefined ? { regex: parsed.regex } : {}),
                ...(parsed.caseSensitive !== undefined
                  ? { caseSensitive: parsed.caseSensitive }
                  : {}),
                ...(parsed.glob !== undefined ? { glob: parsed.glob } : {}),
                ...(parsed.expectedMatches !== undefined
                  ? { expectedMatches: parsed.expectedMatches }
                  : {}),
                ...(parsed.dryRun !== undefined ? { dryRun: parsed.dryRun } : {}),
              }),
            catch: toToolError,
          });
        }),
      ),
  };

  const patchJson: ToolEntry = {
    requiredCapability: "workspace:write",
    requiresActiveTurn: true,
    definition: {
      name: "saint_patch_json",
      description:
        "Format-preserving JSON/JSONC/TOML surgical patcher using RFC 6901 JSON Pointers (e.g. /scripts/lint, /compilerOptions/strict). Preserves comments, key order, and formatting without reading the whole file into context. Full-access threads only.",
      inputSchema: {
        type: "object",
        properties: {
          path: {
            type: "string",
            description: "Workspace-relative path to a .json, .jsonc, or .toml file.",
          },
          etag: { type: "string", description: "Optional etag for optimistic locking." },
          format: {
            type: "string",
            enum: ["json", "jsonc", "toml"],
            description: "Optional format override (inferred from file extension by default).",
          },
          ops: {
            type: "array",
            minItems: 1,
            maxItems: FAST_TOOLS_MAX_STRUCTURED_OPS,
            items: {
              type: "object",
              properties: {
                op: { type: "string", enum: ["set", "remove"], description: "Operation." },
                pointer: {
                  type: "string",
                  description: 'RFC 6901 JSON Pointer (e.g. "/dependencies/effect").',
                },
                value: { description: "New value (required when op is set)." },
              },
              required: ["op", "pointer"],
              additionalProperties: false,
            },
          },
        },
        required: ["path", "ops"],
        additionalProperties: false,
      },
      annotations: { title: "Patch JSON/JSONC/TOML", ...WRITE_TOOL_ANNOTATIONS },
      _meta: FAST_FILE_TOOL_META,
    },
    handler: (args, context) =>
      asToolResult(
        Effect.gen(function* () {
          const parsed = yield* readArgs(() => {
            const relPath = normalizeFastWorkspacePath(
              readStringArg(args, "path", { required: true })!,
            );
            const etag = readStringArg(args, "etag");
            const rawFormat = readStringArg(args, "format");
            let format: FastToolsStructuredFormat | undefined;
            if (rawFormat !== undefined) {
              if (rawFormat !== "json" && rawFormat !== "jsonc" && rawFormat !== "toml") {
                throw new ToolInputError('Argument "format" must be "json", "jsonc", or "toml".');
              }
              format = rawFormat;
            }
            const ops = parseStructuredOpsArg(args);
            return { path: relPath, etag, format, ops };
          });
          const cwd = yield* requireWorkspaceCwd(context);
          return yield* Effect.tryPromise({
            try: () =>
              engine.patchStructured({
                cwd,
                path: parsed.path,
                ...(parsed.etag !== undefined ? { etag: parsed.etag } : {}),
                ...(parsed.format !== undefined ? { format: parsed.format } : {}),
                ops: parsed.ops,
              }),
            catch: toToolError,
          });
        }),
      ),
  };

  const patchSymbol: ToolEntry = {
    requiredCapability: "workspace:write",
    requiresActiveTurn: true,
    definition: {
      name: "saint_patch_symbol",
      description:
        "Replace an entire named symbol (function, class, Class.method, interface, type, enum, struct, trait, impl, const) in place without line numbers or oldText. Uses optimistic ETag locking, preserves EOL/BOM, and verifies syntax + new TS/JS diagnostics. Empty content deletes the symbol. Full-access threads only.",
      inputSchema: {
        type: "object",
        properties: {
          path: { type: "string", description: "Workspace-relative file path." },
          symbol: {
            type: "string",
            description: 'Symbol name or Class.method (e.g. "calculateTotal" or "Calculator.add").',
          },
          content: {
            type: "string",
            description: "Replacement declaration lines for the symbol (empty string deletes it).",
          },
          etag: {
            type: "string",
            description: "Optional etag from saint_code_read for optimistic locking.",
          },
          verify: {
            type: "boolean",
            description:
              "Run post-patch syntax + incremental TS/JS diagnostics check (default: true).",
          },
        },
        required: ["path", "symbol", "content"],
        additionalProperties: false,
      },
      annotations: { title: "Patch symbol by name", ...WRITE_TOOL_ANNOTATIONS },
      _meta: FAST_FILE_TOOL_META,
    },
    handler: (args, context) =>
      asToolResult(
        Effect.gen(function* () {
          const parsed = yield* readArgs(() => {
            const relPath = normalizeFastWorkspacePath(
              readStringArg(args, "path", { required: true })!,
            );
            const symbol = readStringArg(args, "symbol", { required: true })!;
            if (typeof args.content !== "string") {
              throw new ToolInputError('Argument "content" must be a string.');
            }
            const etag = readStringArg(args, "etag");
            const verify = readBooleanArg(args, "verify") !== false;
            return { path: relPath, symbol, content: args.content, etag, verify };
          });
          const cwd = yield* requireWorkspaceCwd(context);
          const symRead = yield* Effect.tryPromise({
            try: () =>
              engine.read({
                cwd,
                path: parsed.path,
                mode: "symbol",
                symbol: parsed.symbol,
              }),
            catch: toToolError,
          });
          if (symRead.unchanged || symRead.mode !== "symbol" || !symRead.matchedSymbol) {
            return yield* Effect.fail(
              new ToolInputError(
                `Unable to resolve symbol "${parsed.symbol}" in "${parsed.path}".`,
              ),
            );
          }
          if (parsed.etag !== undefined && parsed.etag !== symRead.etag) {
            return {
              ok: false,
              stale: true,
              path: symRead.path,
              currentEtag: symRead.etag,
              reason: `File "${symRead.path}" changed on disk (expected ETag ${parsed.etag}, current ${symRead.etag}).`,
              symbol: symRead.matchedSymbol,
            };
          }
          if (symRead.truncated || symRead.lines.length === 0) {
            return yield* Effect.fail(
              new ToolInputError(
                `Symbol "${symRead.matchedSymbol.name}" spans too many lines (${symRead.matchedSymbol.startLine}..${symRead.matchedSymbol.endLine}); use saint_patch_lines for targeted edits.`,
              ),
            );
          }
          const startAnchor = symRead.lines[0]!.split("|", 1)[0]!;
          const endAnchor = symRead.lines[symRead.lines.length - 1]!.split("|", 1)[0]!;

          const shouldVerifyLsp =
            parsed.verify && editorLanguage !== undefined && isLspEligiblePath(parsed.path);
          const beforeDiags = shouldVerifyLsp
            ? yield* Effect.promise(() =>
                snapshotFileDiagnostics({
                  editorLanguage,
                  clientId: lspClientId(context),
                  cwd,
                  relativePath: parsed.path,
                }),
              )
            : [];

          const patched = yield* Effect.tryPromise({
            try: () =>
              engine.patchLines({
                cwd,
                path: parsed.path,
                etag: symRead.etag,
                edits: [{ start: startAnchor, end: endAnchor, content: parsed.content }],
              }),
            catch: toToolError,
          });
          if (!patched.ok) {
            return patched;
          }

          let syntax = patched.syntax;
          if (parsed.verify && isLspEligiblePath(parsed.path) && syntax.ok) {
            const updatedText = yield* Effect.tryPromise({
              try: () => readFile(path.resolve(cwd, parsed.path), "utf8"),
              catch: toToolError,
            }).pipe(Effect.catch(() => Effect.succeed(null)));
            if (updatedText !== null) {
              syntax = checkSyntaxTsFallback(parsed.path, updatedText);
            }
          }

          const newDiagnostics = shouldVerifyLsp
            ? diffNewDiagnostics(
                beforeDiags,
                yield* Effect.promise(() =>
                  snapshotFileDiagnostics({
                    editorLanguage,
                    clientId: lspClientId(context),
                    cwd,
                    relativePath: parsed.path,
                  }),
                ),
              )
            : [];

          return {
            ok: true,
            path: patched.path,
            symbol: symRead.matchedSymbol.name,
            replacedRange: {
              startLine: symRead.matchedSymbol.startLine,
              endLine: symRead.matchedSymbol.endLine,
            },
            linesAdded: patched.linesAdded,
            linesRemoved: patched.linesRemoved,
            newEtag: patched.newEtag,
            syntax,
            ...(shouldVerifyLsp ? { newDiagnostics } : {}),
          };
        }),
      ),
  };

  const writeFileTool: ToolEntry = {
    requiredCapability: "workspace:write",
    requiresActiveTurn: true,
    definition: {
      name: "saint_write_file",
      description:
        "Fast atomic workspace-confined file creator/writer (creates missing parent directories automatically, runs syntax + incremental TS/JS LSP diagnostics). Refuses to overwrite existing files unless overwrite:true or matching etag is passed — prefer saint_patch_lines/saint_patch_symbol for editing existing files, and use saint_write_file for creating brand-new files instead of shell commands. Full-access threads only.",
      inputSchema: {
        type: "object",
        properties: {
          path: { type: "string", description: "Workspace-relative file path to create or write." },
          content: { type: "string", description: "Full UTF-8 text content to write." },
          overwrite: {
            type: "boolean",
            description: "Allow replacing an existing file (default: false).",
          },
          createDirs: {
            type: "boolean",
            description: "Automatically create missing parent directories (default: true).",
          },
          etag: {
            type: "string",
            description:
              "Optional ETag from saint_code_read for optimistic locking when replacing an existing file.",
          },
          verify: {
            type: "boolean",
            description:
              "Run post-write syntax + incremental TS/JS diagnostics check (default: true).",
          },
        },
        required: ["path", "content"],
        additionalProperties: false,
      },
      annotations: { title: "Create or write file", ...WRITE_TOOL_ANNOTATIONS },
      _meta: FAST_FILE_TOOL_META,
    },
    handler: (args, context) =>
      asToolResult(
        Effect.gen(function* () {
          const parsed = yield* readArgs(() => {
            const relPath = normalizeFastWorkspacePath(
              readStringArg(args, "path", { required: true })!,
            );
            if (typeof args.content !== "string") {
              throw new ToolInputError('Argument "content" must be a string.');
            }
            const overwrite = readBooleanArg(args, "overwrite");
            const createDirs = readBooleanArg(args, "createDirs");
            const etag = readStringArg(args, "etag");
            const verify = readBooleanArg(args, "verify") !== false;
            return {
              path: relPath,
              content: args.content,
              overwrite,
              createDirs,
              etag,
              verify,
            };
          });
          const cwd = yield* requireWorkspaceCwd(context);
          const shouldVerifyLsp =
            parsed.verify && editorLanguage !== undefined && isLspEligiblePath(parsed.path);
          const beforeDiags = shouldVerifyLsp
            ? yield* Effect.promise(() =>
                snapshotFileDiagnostics({
                  editorLanguage,
                  clientId: lspClientId(context),
                  cwd,
                  relativePath: parsed.path,
                }),
              )
            : [];

          const result = yield* Effect.tryPromise({
            try: () =>
              engine.writeFile({
                cwd,
                path: parsed.path,
                content: parsed.content,
                ...(parsed.overwrite !== undefined ? { overwrite: parsed.overwrite } : {}),
                ...(parsed.createDirs !== undefined ? { createDirs: parsed.createDirs } : {}),
                ...(parsed.etag !== undefined ? { etag: parsed.etag } : {}),
              }),
            catch: toToolError,
          });

          if (!result.ok) {
            return result;
          }

          let syntax = result.syntax;
          if (parsed.verify && isLspEligiblePath(parsed.path) && syntax.ok) {
            syntax = checkSyntaxTsFallback(parsed.path, parsed.content);
          }

          const newDiagnostics = shouldVerifyLsp
            ? diffNewDiagnostics(
                beforeDiags,
                yield* Effect.promise(() =>
                  snapshotFileDiagnostics({
                    editorLanguage,
                    clientId: lspClientId(context),
                    cwd,
                    relativePath: parsed.path,
                  }),
                ),
              )
            : [];

          return {
            ok: true,
            path: result.path,
            created: result.created,
            bytesWritten: result.bytesWritten,
            totalLines: result.totalLines,
            newEtag: result.newEtag,
            syntax,
            ...(shouldVerifyLsp ? { newDiagnostics } : {}),
          };
        }),
      ),
  };

  const baseTools = [
    repoMapTool,
    codeRead,
    codeSearch,
    writeFileTool,
    patchLines,
    patchSymbol,
    replaceInFiles,
    patchJson,
  ];
  const batchableByName = new Map<string, ToolEntry>(
    baseTools.map((entry) => [entry.definition.name, entry]),
  );
  const FAST_BATCH_MAX_CALLS = 20;
  const FAST_BATCH_READ_CONCURRENCY = 6;
  const FAST_BATCH_TOOL_NAMES = baseTools.map((entry) => entry.definition.name);

  interface BatchSubCall {
    readonly index: number;
    readonly tool: string;
    readonly args: Record<string, unknown>;
    readonly entry: ToolEntry;
  }

  interface BatchSubResult {
    readonly index: number;
    readonly tool: string;
    readonly ok: boolean;
    readonly result?: unknown;
    readonly error?: string;
    readonly skipped?: boolean;
  }

  const executeSubCall = (
    call: BatchSubCall,
    context: ToolContext,
  ): Effect.Effect<BatchSubResult> =>
    Effect.gen(function* () {
      if (!context.callerCapabilities.has(call.entry.requiredCapability)) {
        return {
          index: call.index,
          tool: call.tool,
          ok: false,
          error: `capability_denied: Tool "${call.tool}" requires "${call.entry.requiredCapability}".`,
        };
      }
      if (call.entry.requiresActiveTurn) {
        const turnGate = yield* context.assertCallerTurnActive().pipe(Effect.result);
        if (turnGate._tag === "Failure") {
          return {
            index: call.index,
            tool: call.tool,
            ok: false,
            error: `${turnGate.failure.code}: ${turnGate.failure.message}`,
          };
        }
      }
      const outcome = yield* call.entry.handler(call.args, context);
      const text = outcome.content[0]?.type === "text" ? outcome.content[0].text : "";
      if (outcome.isError) {
        return { index: call.index, tool: call.tool, ok: false, error: text || "Tool error." };
      }
      let parsedBody: unknown = text;
      try {
        parsedBody = JSON.parse(text);
      } catch {
        // Keep raw text when not JSON
      }
      const domainOk =
        parsedBody !== null &&
        typeof parsedBody === "object" &&
        "ok" in parsedBody &&
        (parsedBody as { ok?: unknown }).ok === false
          ? false
          : true;
      return {
        index: call.index,
        tool: call.tool,
        ok: domainOk,
        result: parsedBody,
      };
    });

  const batchTool: ToolEntry = {
    requiredCapability: "thread:read",
    definition: {
      name: "saint_batch",
      description:
        "Execute up to 20 fast code/file tool calls (saint_repo_map, saint_code_read, saint_code_search, saint_write_file, saint_patch_lines, saint_patch_symbol, saint_patch_json, saint_replace_in_files) in one turn. Consecutive read/search calls run in parallel; write calls run sequentially in order with full per-call capability and active-turn checks.",
      inputSchema: {
        type: "object",
        properties: {
          calls: {
            type: "array",
            minItems: 1,
            maxItems: FAST_BATCH_MAX_CALLS,
            items: {
              type: "object",
              properties: {
                tool: {
                  type: "string",
                  enum: FAST_BATCH_TOOL_NAMES,
                  description: "Fast file tool name to invoke.",
                },
                arguments: {
                  type: "object",
                  description: "Arguments matching that tool's input schema.",
                },
              },
              required: ["tool", "arguments"],
              additionalProperties: false,
            },
          },
          stopOnError: {
            type: "boolean",
            description:
              "Abort remaining calls after the first failure (default: true when batch includes writes, false for read-only batches).",
          },
        },
        required: ["calls"],
        additionalProperties: false,
      },
      annotations: {
        title: "Batch fast file tools",
        readOnlyHint: false,
        destructiveHint: false,
        idempotentHint: false,
        openWorldHint: false,
      },
      _meta: FAST_FILE_TOOL_META,
    },
    handler: (args, context) =>
      asToolResult(
        Effect.gen(function* () {
          const parsed = yield* readArgs(() => {
            const rawCalls = args.calls;
            if (
              !Array.isArray(rawCalls) ||
              rawCalls.length === 0 ||
              rawCalls.length > FAST_BATCH_MAX_CALLS
            ) {
              throw new ToolInputError(
                `Argument "calls" must be a non-empty array of at most ${FAST_BATCH_MAX_CALLS} calls.`,
              );
            }
            const calls: BatchSubCall[] = rawCalls.map((item, index) => {
              if (!item || typeof item !== "object" || Array.isArray(item)) {
                throw new ToolInputError(`Argument "calls[${index}]" must be an object.`);
              }
              const record = item as Record<string, unknown>;
              const toolName = typeof record.tool === "string" ? record.tool.trim() : "";
              const entry = batchableByName.get(toolName);
              if (!entry) {
                throw new ToolInputError(
                  `Unsupported batch tool "${toolName}" at calls[${index}]. Allowed: ${FAST_BATCH_TOOL_NAMES.join(", ")}.`,
                );
              }
              const rawArgs = record.arguments;
              if (!rawArgs || typeof rawArgs !== "object" || Array.isArray(rawArgs)) {
                throw new ToolInputError(`Argument "calls[${index}].arguments" must be an object.`);
              }
              return {
                index,
                tool: toolName,
                args: rawArgs as Record<string, unknown>,
                entry,
              };
            });
            const hasWrite = calls.some((c) => c.entry.requiredCapability !== "thread:read");
            const explicitStop = readBooleanArg(args, "stopOnError");
            return {
              calls,
              stopOnError: explicitStop ?? hasWrite,
            };
          });

          const results: BatchSubResult[] = [];
          let aborted = false;
          let cursor = 0;

          while (cursor < parsed.calls.length) {
            if (aborted) {
              const skipped = parsed.calls[cursor]!;
              results.push({
                index: skipped.index,
                tool: skipped.tool,
                ok: false,
                skipped: true,
              });
              cursor += 1;
              continue;
            }

            // Collect contiguous read-only calls into one parallel wave.
            if (parsed.calls[cursor]!.entry.requiredCapability === "thread:read") {
              const wave: BatchSubCall[] = [];
              while (
                cursor < parsed.calls.length &&
                parsed.calls[cursor]!.entry.requiredCapability === "thread:read"
              ) {
                wave.push(parsed.calls[cursor]!);
                cursor += 1;
              }
              const waveResults = yield* Effect.all(
                wave.map((sub) => executeSubCall(sub, context)),
                { concurrency: FAST_BATCH_READ_CONCURRENCY },
              );
              results.push(...waveResults);
              if (parsed.stopOnError && waveResults.some((item) => !item.ok)) {
                aborted = true;
              }
              continue;
            }

            // Write calls execute strictly sequentially in order.
            const writeCall = parsed.calls[cursor]!;
            cursor += 1;
            const res = yield* executeSubCall(writeCall, context);
            results.push(res);
            if (parsed.stopOnError && !res.ok) {
              aborted = true;
            }
          }

          const failed = results.filter((item) => !item.ok).length;
          return {
            ok: failed === 0,
            executed: results.filter((item) => !item.skipped).length,
            failed,
            results,
          };
        }),
      ),
  };

  const ALLOWED_CHECK_COMMANDS = [
    "bun",
    "bunx",
    "node",
    "cargo",
    "rustc",
    "npm",
    "npx",
    "pnpm",
    "vitest",
    "tsc",
    "tsgo",
    "oxlint",
  ] as const;
  const ALLOWED_CHECK_COMMAND_SET = new Set<string>(ALLOWED_CHECK_COMMANDS);
  const ALLOWED_CHECK_RUNNERS = [
    "auto",
    "vitest",
    "node-test",
    "tsc",
    "cargo",
    "oxlint",
    "bun",
    "generic",
  ] as const;
  const RUN_CHECK_MAX_ARGS = 40;
  const RUN_CHECK_MAX_ARG_CHARS = 1_024;
  const RUN_CHECK_DEFAULT_TIMEOUT_MS = 60_000;
  const RUN_CHECK_MAX_TIMEOUT_MS = 300_000;
  const RUN_CHECK_MAX_BUFFER_BYTES = 4 * 1024 * 1024;

  const resolveWorkspaceDirectory = async (
    workspaceRoot: string,
    cwdSubdir?: string,
  ): Promise<{ readonly cwd: string; readonly relativeDir: string }> => {
    let canonicalRoot: string;
    try {
      canonicalRoot = await realpath(workspaceRoot);
    } catch {
      throw new FastToolsError("not_found", `Workspace root "${workspaceRoot}" does not exist.`);
    }
    if (!cwdSubdir || cwdSubdir === "." || cwdSubdir === "./") {
      return { cwd: canonicalRoot, relativeDir: "." };
    }
    const normalizedSubdir = normalizeFastWorkspacePath(cwdSubdir);
    const candidate = path.resolve(canonicalRoot, normalizedSubdir);
    if (!isContainedPath(canonicalRoot, candidate)) {
      throw new FastToolsError(
        "escapes_workspace",
        `Directory "${normalizedSubdir}" escapes the thread workspace.`,
      );
    }
    let realDir: string | null;
    try {
      realDir = await resolveRealPathWithinRoot(canonicalRoot, candidate);
    } catch (cause) {
      const code = (cause as NodeJS.ErrnoException | null)?.code;
      if (code === "ENOENT") {
        throw new FastToolsError("not_found", `Directory "${normalizedSubdir}" does not exist.`);
      }
      throw new FastToolsError(
        "internal",
        `Unable to resolve "${normalizedSubdir}": ${cause instanceof Error ? cause.message : String(cause)}`,
      );
    }
    if (!realDir) {
      throw new FastToolsError(
        "escapes_workspace",
        `Directory "${normalizedSubdir}" resolves outside the thread workspace.`,
      );
    }
    const dirStat = await stat(realDir).catch((cause) => {
      throw new FastToolsError(
        "not_found",
        `Unable to stat "${normalizedSubdir}": ${cause instanceof Error ? cause.message : String(cause)}`,
      );
    });
    if (!dirStat.isDirectory()) {
      throw new FastToolsError("invalid_input", `Path "${normalizedSubdir}" is not a directory.`);
    }
    return { cwd: realDir, relativeDir: normalizedSubdir };
  };

  const runCheck: ToolEntry = {
    requiredCapability: "workspace:write",
    requiresActiveTurn: true,
    definition: {
      name: "saint_run_check",
      description:
        "Run a workspace test, typecheck, lint, or build command (allowlisted dev toolchains only, no shell) and return a compact ANSI-stripped failure summary instead of raw log walls. Full output is stored under fullLogHandle when available so you can page lines with saint_get.",
      inputSchema: {
        type: "object",
        properties: {
          command: {
            type: "string",
            enum: [...ALLOWED_CHECK_COMMANDS],
            description: "Allowlisted toolchain executable (no shell interpolation).",
          },
          args: {
            type: "array",
            maxItems: RUN_CHECK_MAX_ARGS,
            items: { type: "string", maxLength: RUN_CHECK_MAX_ARG_CHARS },
            description: "Explicit argv arguments passed directly to the executable.",
          },
          cwdSubdir: {
            type: "string",
            description: "Optional workspace-relative subdirectory to run the command in.",
          },
          runner: {
            type: "string",
            enum: [...ALLOWED_CHECK_RUNNERS],
            description: "Log parser preset (default: auto-detect from output and command).",
          },
          timeoutMs: {
            type: "integer",
            minimum: 1_000,
            maximum: RUN_CHECK_MAX_TIMEOUT_MS,
            description: "Command timeout in milliseconds (default: 60000, max: 300000).",
          },
          maxFailures: {
            type: "integer",
            minimum: 1,
            maximum: 100,
            description: "Maximum failure entries returned in the summary (default: 30).",
          },
        },
        required: ["command"],
        additionalProperties: false,
      },
      annotations: {
        title: "Run filtered check",
        readOnlyHint: false,
        destructiveHint: false,
        idempotentHint: false,
        openWorldHint: false,
      },
      _meta: FAST_FILE_TOOL_META,
    },
    handler: (args, context) =>
      asToolResult(
        Effect.gen(function* () {
          const parsed = yield* readArgs(() => {
            const command = readStringArg(args, "command", { required: true })!.trim();
            if (!ALLOWED_CHECK_COMMAND_SET.has(command)) {
              throw new ToolInputError(
                `Unsupported check command "${command}". Allowed: ${ALLOWED_CHECK_COMMANDS.join(", ")}.`,
              );
            }
            const rawArgs = args.args;
            let argv: string[] = [];
            if (rawArgs !== undefined) {
              if (!Array.isArray(rawArgs) || rawArgs.length > RUN_CHECK_MAX_ARGS) {
                throw new ToolInputError(
                  `Argument "args" must be an array of at most ${RUN_CHECK_MAX_ARGS} strings.`,
                );
              }
              argv = rawArgs.map((item, index) => {
                if (typeof item !== "string") {
                  throw new ToolInputError(`Argument "args[${index}]" must be a string.`);
                }
                if (item.includes("\0") || item.length > RUN_CHECK_MAX_ARG_CHARS) {
                  throw new ToolInputError(
                    `Argument "args[${index}]" must not contain NUL bytes and must be <= ${RUN_CHECK_MAX_ARG_CHARS} chars.`,
                  );
                }
                return item;
              });
            }
            const cwdSubdir = readStringArg(args, "cwdSubdir");
            const rawRunner = readStringArg(args, "runner") ?? "auto";
            if (!(ALLOWED_CHECK_RUNNERS as readonly string[]).includes(rawRunner)) {
              throw new ToolInputError(
                `Argument "runner" must be one of: ${ALLOWED_CHECK_RUNNERS.join(", ")}.`,
              );
            }
            const runner = rawRunner as CheckLogRunnerKind | "auto";
            const timeoutMs =
              readIntArg(args, "timeoutMs", { min: 1_000, max: RUN_CHECK_MAX_TIMEOUT_MS }) ??
              RUN_CHECK_DEFAULT_TIMEOUT_MS;
            const maxFailures = readIntArg(args, "maxFailures", { min: 1, max: 100 });
            return { command, args: argv, cwdSubdir, runner, timeoutMs, maxFailures };
          });

          const workspaceRoot = yield* requireWorkspaceCwd(context);
          const resolved = yield* Effect.tryPromise({
            try: () => resolveWorkspaceDirectory(workspaceRoot, parsed.cwdSubdir),
            catch: toToolError,
          });

          const startedAt = Date.now();
          const proc = yield* Effect.tryPromise({
            try: () =>
              runProcess(parsed.command, parsed.args, {
                cwd: resolved.cwd,
                allowNonZeroExit: true,
                timeoutMs: parsed.timeoutMs,
                maxBufferBytes: RUN_CHECK_MAX_BUFFER_BYTES,
                outputMode: "truncate",
              }),
            catch: toToolError,
          });
          const durationMs = Date.now() - startedAt;

          const filtered = filterCheckLog({
            command: parsed.command,
            args: parsed.args,
            stdout: proc.stdout,
            stderr: proc.stderr,
            exitCode: proc.code,
            timedOut: proc.timedOut,
            runner: parsed.runner,
            ...(parsed.maxFailures !== undefined ? { maxFailures: parsed.maxFailures } : {}),
          });

          const rawCombined =
            proc.stdout && proc.stderr
              ? `${proc.stdout}\n${proc.stderr}`
              : proc.stdout || proc.stderr || "";
          const fullLogLines =
            rawCombined.length === 0 ? 0 : rawCombined.replaceAll("\r\n", "\n").split("\n").length;

          let fullLogHandle: string | undefined;
          if (ledger && rawCombined.length > 0) {
            const provenance =
              `saint_run_check:${parsed.command}${parsed.args.length > 0 ? ` ${parsed.args.join(" ")}` : ""}`.slice(
                0,
                200,
              );
            const stored = yield* ledger
              .putHandle({
                kind: "log",
                content: rawCombined,
                mime: "text/plain",
                provenance,
                taint: "untrusted",
                createdBy: `thread:${context.callerThreadId}`,
              })
              .pipe(Effect.catch(() => Effect.succeed(null)));
            if (stored) {
              fullLogHandle = String(stored);
            }
          }

          return {
            ...filtered,
            command: parsed.command,
            cwd: resolved.relativeDir,
            durationMs,
            ...(proc.stdoutTruncated || proc.stderrTruncated ? { outputTruncated: true } : {}),
            ...(fullLogHandle
              ? {
                  fullLogHandle,
                  fullLogLines,
                }
              : {}),
          };
        }),
      ),
  };

  return [
    repoMapTool,
    codeRead,
    codeSearch,
    batchTool,
    writeFileTool,
    patchLines,
    patchSymbol,
    replaceInFiles,
    patchJson,
    runCheck,
  ];
}
