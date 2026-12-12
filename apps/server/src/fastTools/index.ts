// FILE: index.ts
// Purpose: Public entrypoint for Saint Fast Tools engine selection (Rust bridge
//          when SAINT_RUST_TOOLS_PORT/TOKEN are configured, TypeScript fallback otherwise).
// Layer: Fast Tools core

import type { FastToolsEngine } from "./engine.ts";
import {
  createResilientFastToolsEngine,
  createRustBridgeFastToolsEngine,
  readRustFastToolsBridgeEnv,
  type RustFastToolsBridgeConfig,
} from "./rustBridgeEngine.ts";
import { createTsFastToolsEngine } from "./tsEngine.ts";

export type { FastToolsEngine } from "./engine.ts";
export {
  computeFileEtag,
  computeLineHash,
  formatAnchor,
  formatHashLine,
  parseAnchor,
  xxh32,
} from "./hashline.ts";
export { FastToolsError, normalizeFastWorkspacePath } from "./paths.ts";
export {
  createResilientFastToolsEngine,
  createRustBridgeFastToolsEngine,
  readRustFastToolsBridgeEnv,
  RustBridgeTransportError,
  type RustFastToolsBridgeConfig,
} from "./rustBridgeEngine.ts";
export { createTsFastToolsEngine, walkWorkspaceFiles } from "./tsEngine.ts";
export { checkSyntaxTsFallback } from "./outline.ts";
export {
  collapseRepeatedLines,
  detectCheckLogRunner,
  filterCheckLog,
  simulateCarriageReturns,
  stripAnsi,
  type CheckLogRunnerKind,
  type FilterCheckLogInput,
  type FilteredCheckLogResult,
  type FilteredLogFailure,
} from "./logFilter.ts";
export { diffNewDiagnostics, isLspEligiblePath, snapshotFileDiagnostics } from "./verify.ts";

export function createDefaultFastToolsEngine(options?: {
  readonly env?: NodeJS.ProcessEnv | undefined;
  readonly bridgeConfig?: RustFastToolsBridgeConfig | null | undefined;
  readonly onFallback?: ((op: string, error: Error) => void) | undefined;
}): FastToolsEngine {
  const fallback = createTsFastToolsEngine();
  const bridge =
    options?.bridgeConfig !== undefined
      ? options.bridgeConfig
      : readRustFastToolsBridgeEnv(options?.env);
  if (!bridge) {
    return fallback;
  }
  const primary = createRustBridgeFastToolsEngine(bridge);
  return createResilientFastToolsEngine({
    primary,
    fallback,
    ...(options?.onFallback ? { onFallback: options.onFallback } : {}),
  });
}
