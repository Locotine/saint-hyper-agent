// FILE: engine.ts
// Purpose: Unified FastToolsEngine contract implemented by both the native Rust
//          bridge client (`rustBridgeEngine.ts`) and the TypeScript fallback (`tsEngine.ts`).
// Layer: Fast Tools core

import type {
  FastToolsPatchLinesRequest,
  FastToolsPatchLinesResponse,
  FastToolsPatchStructuredRequest,
  FastToolsPatchStructuredResponse,
  FastToolsReadRequest,
  FastToolsReadResponse,
  FastToolsReplaceInFilesRequest,
  FastToolsReplaceInFilesResponse,
  FastToolsRepoMapRequest,
  FastToolsRepoMapResponse,
  FastToolsSearchRequest,
  FastToolsSearchResponse,
  FastToolsSyntaxCheckRequest,
  FastToolsSyntaxResult,
  FastToolsWriteFileRequest,
  FastToolsWriteFileResponse,
} from "@saint/contracts";

export interface FastToolsEngine {
  readonly backend: "rust" | "typescript";
  read(request: FastToolsReadRequest): Promise<FastToolsReadResponse>;
  search(request: FastToolsSearchRequest): Promise<FastToolsSearchResponse>;
  patchLines(request: FastToolsPatchLinesRequest): Promise<FastToolsPatchLinesResponse>;
  replaceInFiles(request: FastToolsReplaceInFilesRequest): Promise<FastToolsReplaceInFilesResponse>;
  patchStructured(
    request: FastToolsPatchStructuredRequest,
  ): Promise<FastToolsPatchStructuredResponse>;
  syntaxCheck(request: FastToolsSyntaxCheckRequest): Promise<FastToolsSyntaxResult>;
  repoMap(request: FastToolsRepoMapRequest): Promise<FastToolsRepoMapResponse>;
  writeFile(request: FastToolsWriteFileRequest): Promise<FastToolsWriteFileResponse>;
  dispose?: () => void;
}
