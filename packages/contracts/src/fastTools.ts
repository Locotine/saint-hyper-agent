// FILE: fastTools.ts
// Purpose: Cross-process schemas and wire protocol for Saint Fast Tools
//          (shared by the Rust desktop host `fast_tools_host` and TS server fallback).
// Layer: Shared contracts
// Exports: FastTools request/response schemas, bridge envelope types, limits.

import { Schema } from "effect";
import { NonNegativeInt, PositiveInt, TrimmedNonEmptyString } from "./baseSchemas";

export const FAST_TOOLS_PROTOCOL_VERSION = 1 as const;
export const FAST_TOOLS_MAX_FILE_BYTES = 2 * 1024 * 1024;
export const FAST_TOOLS_MAX_WRITE_BYTES = 1 * 1024 * 1024;
export const FAST_TOOLS_MAX_MESSAGE_BYTES = 4 * 1024 * 1024;
export const FAST_TOOLS_MAX_READ_LINES = 500;
export const FAST_TOOLS_DEFAULT_READ_LINES = 200;
export const FAST_TOOLS_WHOLE_FILE_LINES = 400;
export const FAST_TOOLS_WHOLE_FILE_BYTES = 64 * 1024;
export const FAST_TOOLS_MAX_SEARCH_LIMIT = 200;
export const FAST_TOOLS_DEFAULT_SEARCH_LIMIT = 50;
export const FAST_TOOLS_MAX_SEARCH_CONTEXT = 3;
export const FAST_TOOLS_MAX_EDITS_PER_PATCH = 200;
export const FAST_TOOLS_MAX_REPLACE_FILES = 200;
export const FAST_TOOLS_MAX_STRUCTURED_OPS = 100;
export const FAST_TOOLS_DEFAULT_REPO_MAP_BUDGET_TOKENS = 1_500;
export const FAST_TOOLS_MAX_REPO_MAP_BUDGET_TOKENS = 8_000;
export const FAST_TOOLS_MAX_SEARCH_LINE_CHARS = 240;

export const FAST_TOOLS_ANCHOR_PATTERN = /^(?:0#00|[1-9]\d*#[0-9a-z]{2})$/;

const FastPath = TrimmedNonEmptyString.check(Schema.isMaxLength(4_096));
const FastAnchor = Schema.String.check(Schema.isPattern(FAST_TOOLS_ANCHOR_PATTERN));

export const FastToolsErrorCode = Schema.Literals([
  "invalid_input",
  "escapes_workspace",
  "not_found",
  "file_too_large",
  "binary_file",
  "symbol_not_found",
  "parse_error",
  "pointer_not_found",
  "write_failed",
  "unauthorized",
  "internal",
]);
export type FastToolsErrorCode = typeof FastToolsErrorCode.Type;

export const FastToolsErrorPayload = Schema.Struct({
  code: FastToolsErrorCode,
  message: Schema.String,
});
export type FastToolsErrorPayload = typeof FastToolsErrorPayload.Type;

// ---------------------------------------------------------------------------
// 1. Read (lines | outline | symbol)
// ---------------------------------------------------------------------------

export const FastToolsReadMode = Schema.Literals(["lines", "outline", "symbol"]);
export type FastToolsReadMode = typeof FastToolsReadMode.Type;

export const FastToolsReadRequest = Schema.Struct({
  cwd: FastPath,
  path: FastPath,
  mode: FastToolsReadMode,
  start: Schema.optional(PositiveInt),
  end: Schema.optional(PositiveInt),
  symbol: Schema.optional(TrimmedNonEmptyString.check(Schema.isMaxLength(256))),
  ifNoneMatch: Schema.optional(TrimmedNonEmptyString.check(Schema.isMaxLength(128))),
});
export type FastToolsReadRequest = typeof FastToolsReadRequest.Type;

export const FastToolsOutlineSymbol = Schema.Struct({
  kind: Schema.String,
  name: Schema.String,
  signature: Schema.String,
  startLine: PositiveInt,
  endLine: PositiveInt,
  anchor: FastAnchor,
});
export type FastToolsOutlineSymbol = typeof FastToolsOutlineSymbol.Type;

export const FastToolsReadUnchangedResponse = Schema.Struct({
  unchanged: Schema.Literal(true),
  path: Schema.String,
  etag: Schema.String,
  totalLines: NonNegativeInt,
});
export type FastToolsReadUnchangedResponse = typeof FastToolsReadUnchangedResponse.Type;

export const FastToolsReadLinesResponse = Schema.Struct({
  unchanged: Schema.Literal(false),
  mode: Schema.Literals(["lines", "symbol"]),
  path: Schema.String,
  etag: Schema.String,
  totalLines: NonNegativeInt,
  startLine: NonNegativeInt,
  endLine: NonNegativeInt,
  truncated: Schema.Boolean,
  lines: Schema.Array(Schema.String),
  matchedSymbol: Schema.optional(FastToolsOutlineSymbol),
  moreSymbols: Schema.optional(Schema.Array(Schema.String)),
});
export type FastToolsReadLinesResponse = typeof FastToolsReadLinesResponse.Type;

export const FastToolsReadOutlineResponse = Schema.Struct({
  unchanged: Schema.Literal(false),
  mode: Schema.Literal("outline"),
  path: Schema.String,
  etag: Schema.String,
  totalLines: NonNegativeInt,
  language: Schema.NullOr(Schema.String),
  imports: Schema.Array(Schema.String),
  symbols: Schema.Array(FastToolsOutlineSymbol),
});
export type FastToolsReadOutlineResponse = typeof FastToolsReadOutlineResponse.Type;

export const FastToolsReadResponse = Schema.Union([
  FastToolsReadUnchangedResponse,
  FastToolsReadLinesResponse,
  FastToolsReadOutlineResponse,
]);
export type FastToolsReadResponse = typeof FastToolsReadResponse.Type;

// ---------------------------------------------------------------------------
// 2. Search
// ---------------------------------------------------------------------------

export const FastToolsSearchRequest = Schema.Struct({
  cwd: FastPath,
  query: TrimmedNonEmptyString.check(Schema.isMaxLength(1_024)),
  regex: Schema.optional(Schema.Boolean),
  caseSensitive: Schema.optional(Schema.Boolean),
  glob: Schema.optional(TrimmedNonEmptyString.check(Schema.isMaxLength(512))),
  context: Schema.optional(
    NonNegativeInt.check(Schema.isLessThanOrEqualTo(FAST_TOOLS_MAX_SEARCH_CONTEXT)),
  ),
  limit: Schema.optional(
    PositiveInt.check(Schema.isLessThanOrEqualTo(FAST_TOOLS_MAX_SEARCH_LIMIT)),
  ),
});
export type FastToolsSearchRequest = typeof FastToolsSearchRequest.Type;

export const FastToolsSearchMatch = Schema.Struct({
  path: Schema.String,
  line: PositiveInt,
  hash: Schema.String,
  text: Schema.String,
  before: Schema.optional(Schema.Array(Schema.String)),
  after: Schema.optional(Schema.Array(Schema.String)),
});
export type FastToolsSearchMatch = typeof FastToolsSearchMatch.Type;

export const FastToolsSearchResponse = Schema.Struct({
  matches: Schema.Array(FastToolsSearchMatch),
  symbols: Schema.optional(Schema.Record(Schema.String, Schema.Array(Schema.String))),
  totalMatches: NonNegativeInt,
  truncated: Schema.Boolean,
  filesSearched: NonNegativeInt,
});
export type FastToolsSearchResponse = typeof FastToolsSearchResponse.Type;

// ---------------------------------------------------------------------------
// 3. Syntax Check
// ---------------------------------------------------------------------------

export const FastToolsSyntaxError = Schema.Struct({
  line: PositiveInt,
  column: PositiveInt,
  endLine: PositiveInt,
  endColumn: PositiveInt,
  message: Schema.String,
});
export type FastToolsSyntaxError = typeof FastToolsSyntaxError.Type;

export const FastToolsSyntaxResult = Schema.Struct({
  checked: Schema.Boolean,
  language: Schema.NullOr(Schema.String),
  ok: Schema.Boolean,
  errors: Schema.Array(FastToolsSyntaxError),
});
export type FastToolsSyntaxResult = typeof FastToolsSyntaxResult.Type;

export const FastToolsSyntaxCheckRequest = Schema.Struct({
  cwd: FastPath,
  path: FastPath,
});
export type FastToolsSyntaxCheckRequest = typeof FastToolsSyntaxCheckRequest.Type;

// ---------------------------------------------------------------------------
// 4. Patch Lines (anchor-based in-place patcher)
// ---------------------------------------------------------------------------

export const FastToolsLineReplaceEdit = Schema.Struct({
  start: FastAnchor,
  end: Schema.optional(FastAnchor),
  content: Schema.String,
});
export type FastToolsLineReplaceEdit = typeof FastToolsLineReplaceEdit.Type;

export const FastToolsLineInsertAfterEdit = Schema.Struct({
  after: FastAnchor,
  content: Schema.String,
});
export type FastToolsLineInsertAfterEdit = typeof FastToolsLineInsertAfterEdit.Type;

export const FastToolsLineInsertBeforeEdit = Schema.Struct({
  before: FastAnchor,
  content: Schema.String,
});
export type FastToolsLineInsertBeforeEdit = typeof FastToolsLineInsertBeforeEdit.Type;

export const FastToolsLineEdit = Schema.Union([
  FastToolsLineReplaceEdit,
  FastToolsLineInsertAfterEdit,
  FastToolsLineInsertBeforeEdit,
]);
export type FastToolsLineEdit = typeof FastToolsLineEdit.Type;

export const FastToolsPatchLinesRequest = Schema.Struct({
  cwd: FastPath,
  path: FastPath,
  etag: Schema.optional(TrimmedNonEmptyString.check(Schema.isMaxLength(128))),
  edits: Schema.Array(FastToolsLineEdit).check(
    Schema.isMinLength(1),
    Schema.isMaxLength(FAST_TOOLS_MAX_EDITS_PER_PATCH),
  ),
});
export type FastToolsPatchLinesRequest = typeof FastToolsPatchLinesRequest.Type;

export const FastToolsAnchorWindow = Schema.Struct({
  anchor: Schema.String,
  reason: Schema.String,
  startLine: NonNegativeInt,
  endLine: NonNegativeInt,
  lines: Schema.Array(Schema.String),
});
export type FastToolsAnchorWindow = typeof FastToolsAnchorWindow.Type;

export const FastToolsPatchLinesAppliedResponse = Schema.Struct({
  ok: Schema.Literal(true),
  path: Schema.String,
  hunksApplied: NonNegativeInt,
  linesAdded: NonNegativeInt,
  linesRemoved: NonNegativeInt,
  previousEtag: Schema.String,
  newEtag: Schema.String,
  syntax: FastToolsSyntaxResult,
});
export type FastToolsPatchLinesAppliedResponse = typeof FastToolsPatchLinesAppliedResponse.Type;

export const FastToolsPatchLinesStaleResponse = Schema.Struct({
  ok: Schema.Literal(false),
  stale: Schema.Literal(true),
  path: Schema.String,
  currentEtag: Schema.String,
  reason: Schema.String,
  windows: Schema.Array(FastToolsAnchorWindow),
});
export type FastToolsPatchLinesStaleResponse = typeof FastToolsPatchLinesStaleResponse.Type;

export const FastToolsPatchLinesResponse = Schema.Union([
  FastToolsPatchLinesAppliedResponse,
  FastToolsPatchLinesStaleResponse,
]);
export type FastToolsPatchLinesResponse = typeof FastToolsPatchLinesResponse.Type;

// ---------------------------------------------------------------------------
// 5. Replace in Files (multi-file atomic replace)
// ---------------------------------------------------------------------------

export const FastToolsReplaceInFilesRequest = Schema.Struct({
  cwd: FastPath,
  pattern: TrimmedNonEmptyString.check(Schema.isMaxLength(1_024)),
  regex: Schema.optional(Schema.Boolean),
  caseSensitive: Schema.optional(Schema.Boolean),
  replacement: Schema.String.check(Schema.isMaxLength(16_384)),
  glob: Schema.optional(TrimmedNonEmptyString.check(Schema.isMaxLength(512))),
  maxFiles: PositiveInt.check(Schema.isLessThanOrEqualTo(FAST_TOOLS_MAX_REPLACE_FILES)),
  expectedMatches: Schema.optional(NonNegativeInt),
  dryRun: Schema.optional(Schema.Boolean),
});
export type FastToolsReplaceInFilesRequest = typeof FastToolsReplaceInFilesRequest.Type;

export const FastToolsReplaceFileSummary = Schema.Struct({
  path: Schema.String,
  matches: NonNegativeInt,
  sample: Schema.optional(Schema.String),
});
export type FastToolsReplaceFileSummary = typeof FastToolsReplaceFileSummary.Type;

export const FastToolsReplaceInFilesAppliedResponse = Schema.Struct({
  ok: Schema.Literal(true),
  dryRun: Schema.Boolean,
  totalMatches: NonNegativeInt,
  filesChanged: NonNegativeInt,
  files: Schema.Array(FastToolsReplaceFileSummary),
});
export type FastToolsReplaceInFilesAppliedResponse =
  typeof FastToolsReplaceInFilesAppliedResponse.Type;

export const FastToolsReplaceInFilesRejectedResponse = Schema.Struct({
  ok: Schema.Literal(false),
  dryRun: Schema.Boolean,
  reason: Schema.Literals(["max_files_exceeded", "expected_matches_mismatch"]),
  message: Schema.String,
  totalMatches: NonNegativeInt,
  filesChanged: NonNegativeInt,
  maxFiles: PositiveInt,
  expectedMatches: Schema.optional(NonNegativeInt),
  files: Schema.Array(FastToolsReplaceFileSummary),
});
export type FastToolsReplaceInFilesRejectedResponse =
  typeof FastToolsReplaceInFilesRejectedResponse.Type;

export const FastToolsReplaceInFilesResponse = Schema.Union([
  FastToolsReplaceInFilesAppliedResponse,
  FastToolsReplaceInFilesRejectedResponse,
]);
export type FastToolsReplaceInFilesResponse = typeof FastToolsReplaceInFilesResponse.Type;

// ---------------------------------------------------------------------------
// 6. Patch Structured (JSON / JSONC / TOML via JSON Pointer)
// ---------------------------------------------------------------------------

export const FastToolsStructuredFormat = Schema.Literals(["json", "jsonc", "toml"]);
export type FastToolsStructuredFormat = typeof FastToolsStructuredFormat.Type;

export const FastToolsStructuredOp = Schema.Struct({
  op: Schema.Literals(["set", "remove"]),
  pointer: Schema.String.check(Schema.isMaxLength(1_024)),
  value: Schema.optional(Schema.Unknown),
});
export type FastToolsStructuredOp = typeof FastToolsStructuredOp.Type;

export const FastToolsPatchStructuredRequest = Schema.Struct({
  cwd: FastPath,
  path: FastPath,
  etag: Schema.optional(TrimmedNonEmptyString.check(Schema.isMaxLength(128))),
  format: Schema.optional(FastToolsStructuredFormat),
  ops: Schema.Array(FastToolsStructuredOp).check(
    Schema.isMinLength(1),
    Schema.isMaxLength(FAST_TOOLS_MAX_STRUCTURED_OPS),
  ),
});
export type FastToolsPatchStructuredRequest = typeof FastToolsPatchStructuredRequest.Type;

export const FastToolsStructuredChange = Schema.Struct({
  pointer: Schema.String,
  op: Schema.Literals(["set", "remove"]),
  previousValue: Schema.optional(Schema.Unknown),
  newValue: Schema.optional(Schema.Unknown),
});
export type FastToolsStructuredChange = typeof FastToolsStructuredChange.Type;

export const FastToolsPatchStructuredAppliedResponse = Schema.Struct({
  ok: Schema.Literal(true),
  path: Schema.String,
  format: FastToolsStructuredFormat,
  previousEtag: Schema.String,
  newEtag: Schema.String,
  changes: Schema.Array(FastToolsStructuredChange),
});
export type FastToolsPatchStructuredAppliedResponse =
  typeof FastToolsPatchStructuredAppliedResponse.Type;

export const FastToolsPatchStructuredStaleResponse = Schema.Struct({
  ok: Schema.Literal(false),
  stale: Schema.Literal(true),
  path: Schema.String,
  currentEtag: Schema.String,
  reason: Schema.String,
});
export type FastToolsPatchStructuredStaleResponse =
  typeof FastToolsPatchStructuredStaleResponse.Type;

export const FastToolsPatchStructuredResponse = Schema.Union([
  FastToolsPatchStructuredAppliedResponse,
  FastToolsPatchStructuredStaleResponse,
]);
export type FastToolsPatchStructuredResponse = typeof FastToolsPatchStructuredResponse.Type;

// ---------------------------------------------------------------------------
// 7. Repo Map (PageRank-ranked workspace structural map)
// ---------------------------------------------------------------------------

export const FastToolsRepoMapRequest = Schema.Struct({
  cwd: FastPath,
  budgetTokens: Schema.optional(
    PositiveInt.check(Schema.isLessThanOrEqualTo(FAST_TOOLS_MAX_REPO_MAP_BUDGET_TOKENS)),
  ),
  focusPaths: Schema.optional(Schema.Array(FastPath).check(Schema.isMaxLength(20))),
  glob: Schema.optional(TrimmedNonEmptyString.check(Schema.isMaxLength(512))),
});
export type FastToolsRepoMapRequest = typeof FastToolsRepoMapRequest.Type;

export const FastToolsRepoMapResponse = Schema.Struct({
  filesScanned: NonNegativeInt,
  filesIncluded: NonNegativeInt,
  symbolsIncluded: NonNegativeInt,
  totalSymbols: NonNegativeInt,
  truncated: Schema.Boolean,
  map: Schema.String,
});
export type FastToolsRepoMapResponse = typeof FastToolsRepoMapResponse.Type;

// ---------------------------------------------------------------------------
// 8. Write File (atomic workspace-confined create or overwrite)
// ---------------------------------------------------------------------------

export const FastToolsWriteFileRequest = Schema.Struct({
  cwd: FastPath,
  path: FastPath,
  content: Schema.String.check(Schema.isMaxLength(FAST_TOOLS_MAX_WRITE_BYTES)),
  overwrite: Schema.optional(Schema.Boolean),
  createDirs: Schema.optional(Schema.Boolean),
  etag: Schema.optional(TrimmedNonEmptyString.check(Schema.isMaxLength(128))),
});
export type FastToolsWriteFileRequest = typeof FastToolsWriteFileRequest.Type;

export const FastToolsWriteFileAppliedResponse = Schema.Struct({
  ok: Schema.Literal(true),
  path: Schema.String,
  created: Schema.Boolean,
  bytesWritten: NonNegativeInt,
  totalLines: NonNegativeInt,
  newEtag: Schema.String,
  syntax: FastToolsSyntaxResult,
});
export type FastToolsWriteFileAppliedResponse = typeof FastToolsWriteFileAppliedResponse.Type;

export const FastToolsWriteFileConflictResponse = Schema.Struct({
  ok: Schema.Literal(false),
  conflict: Schema.Literal(true),
  path: Schema.String,
  currentEtag: Schema.String,
  reason: Schema.String,
});
export type FastToolsWriteFileConflictResponse = typeof FastToolsWriteFileConflictResponse.Type;

export const FastToolsWriteFileResponse = Schema.Union([
  FastToolsWriteFileAppliedResponse,
  FastToolsWriteFileConflictResponse,
]);
export type FastToolsWriteFileResponse = typeof FastToolsWriteFileResponse.Type;

// ---------------------------------------------------------------------------
// 9. Bridge Wire Envelope (line-delimited JSON over 127.0.0.1 TCP)
// ---------------------------------------------------------------------------

export const FastToolsBridgeOp = Schema.Literals([
  "read",
  "search",
  "patchLines",
  "replaceInFiles",
  "patchStructured",
  "syntaxCheck",
  "repoMap",
  "writeFile",
]);
export type FastToolsBridgeOp = typeof FastToolsBridgeOp.Type;

export interface FastToolsBridgeHello {
  readonly type: "hello";
  readonly token: string;
}

export interface FastToolsBridgeReady {
  readonly type: "ready";
  readonly version: typeof FAST_TOOLS_PROTOCOL_VERSION;
}

export interface FastToolsBridgeRequestEnvelope<
  Op extends FastToolsBridgeOp = FastToolsBridgeOp,
  Params = unknown,
> {
  readonly id: string;
  readonly op: Op;
  readonly params: Params;
}

export type FastToolsBridgeResponseEnvelope<Result = unknown> =
  | {
      readonly id: string;
      readonly ok: true;
      readonly result: Result;
    }
  | {
      readonly id: string;
      readonly ok: false;
      readonly error: FastToolsErrorPayload;
    };
