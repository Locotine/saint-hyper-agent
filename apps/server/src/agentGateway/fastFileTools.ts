// FILE: fastFileTools.ts
// Purpose: Exposes Saint's Fast Tools (hashline read/outline/symbol, ripgrep-style
//          search, anchor-based in-place patcher, multi-file atomic replace, and
//          format-preserving JSON/JSONC/TOML patcher) as Agent Gateway MCP tools.
// Layer: Agent gateway tools

import { readFile } from "node:fs/promises";
import path from "node:path";

import {
  FAST_TOOLS_MAX_EDITS_PER_PATCH,
  FAST_TOOLS_MAX_REPLACE_FILES,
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
  isLspEligiblePath,
  normalizeFastWorkspacePath,
  snapshotFileDiagnostics,
  type FastToolsEngine,
} from "../fastTools/index.ts";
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
  readonly resolveWorkspaceRoot: (context: ToolContext) => Effect.Effect<string | null>;
}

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

export function makeAgentGatewayFastFileTools(input: FastFileToolsInput): ReadonlyArray<ToolEntry> {
  const { engine, editorLanguage, resolveWorkspaceRoot } = input;

  const requireWorkspaceCwd = (context: ToolContext): Effect.Effect<string, ToolInputError> =>
    resolveWorkspaceRoot(context).pipe(
      Effect.flatMap((cwd) =>
        cwd
          ? Effect.succeed(cwd)
          : Effect.fail(new ToolInputError("This thread has no workspace directory.")),
      ),
    );

  const codeRead: ToolEntry = {
    requiredCapability: "thread:read",
    definition: {
      name: "saint_code_read",
      description:
        "Fast workspace-confined code reader returning etag and hash-anchored lines (L#hh|code) ready for saint_patch_lines. Use mode:'outline' for imports + symbol signatures/spans, mode:'symbol' for one named symbol, or mode:'lines' for a bounded line range. Pass ifNoneMatch with a prior etag to get UNCHANGED with zero body tokens.",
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
        },
        required: ["path"],
        additionalProperties: false,
      },
      annotations: { title: "Fast code read", ...READ_ONLY_TOOL_ANNOTATIONS },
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
            return { path: relPath, mode, start, end, symbol, ifNoneMatch };
          });
          const cwd = yield* requireWorkspaceCwd(context);
          const result = yield* Effect.tryPromise({
            try: () =>
              engine.read({
                cwd,
                path: parsed.path,
                mode: parsed.mode,
                ...(parsed.start !== undefined ? { start: parsed.start } : {}),
                ...(parsed.end !== undefined ? { end: parsed.end } : {}),
                ...(parsed.symbol !== undefined ? { symbol: parsed.symbol } : {}),
                ...(parsed.ifNoneMatch !== undefined ? { ifNoneMatch: parsed.ifNoneMatch } : {}),
              }),
            catch: toToolError,
          });
          if (result.unchanged) {
            return {
              unchanged: true,
              path: result.path,
              etag: result.etag,
              totalLines: result.totalLines,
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

  return [codeRead, codeSearch, patchLines, patchSymbol, replaceInFiles, patchJson];
}
