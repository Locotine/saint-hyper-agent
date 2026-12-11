// FILE: verify.ts
// Purpose: Post-patch verification combining engine syntax checks with incremental
//          TypeScript/JavaScript LSP diagnostics (reporting only NEW diagnostics).
// Layer: Fast Tools core

import { readFile } from "node:fs/promises";
import path from "node:path";

import type { EditorDiagnostic } from "@saint/contracts";
import type { EditorLanguageShape } from "../editor/Services/EditorLanguage.ts";
import { utf16OffsetToLineCharacter } from "../agentGateway/editorTools.ts";

const LSP_SOURCE_FILE_PATTERN = /\.(?:[cm]?[jt]s|[jt]sx)$/i;
const MAX_NEW_DIAGNOSTICS = 25;

export interface CompactDiagnostic {
  readonly severity: EditorDiagnostic["severity"];
  readonly code: number;
  readonly line: number;
  readonly character: number;
  readonly message: string;
}

export function isLspEligiblePath(relativePath: string): boolean {
  return LSP_SOURCE_FILE_PATTERN.test(relativePath);
}

function diagnosticKey(diag: CompactDiagnostic): string {
  return `${diag.severity}|${diag.code}|${diag.message}`;
}

export async function snapshotFileDiagnostics(input: {
  readonly editorLanguage?: EditorLanguageShape | undefined;
  readonly clientId: string;
  readonly cwd: string;
  readonly relativePath: string;
}): Promise<CompactDiagnostic[]> {
  if (!input.editorLanguage || !isLspEligiblePath(input.relativePath)) {
    return [];
  }
  try {
    const contents = await readFile(path.resolve(input.cwd, input.relativePath), "utf8");
    const result = await input.editorLanguage.request(input.clientId, {
      cwd: input.cwd,
      relativePath: input.relativePath,
      documents: [{ relativePath: input.relativePath, contents, version: 1 }],
      operation: "diagnostics",
      offset: 0,
      length: 0,
    });
    return (result.diagnostics ?? [])
      .filter((diag) => diag.severity === "error" || diag.severity === "warning")
      .map((diag) => {
        const pos = utf16OffsetToLineCharacter(contents, diag.start);
        return {
          severity: diag.severity,
          code: diag.code,
          line: pos.line,
          character: pos.character,
          message: diag.message,
        };
      });
  } catch {
    return [];
  }
}

/**
 * Compute only diagnostics that were NOT already present before the patch.
 * Compares by `(severity, code, message)` multiset so shifted line numbers
 * on pre-existing issues do not look like newly introduced errors.
 */
export function diffNewDiagnostics(
  before: readonly CompactDiagnostic[],
  after: readonly CompactDiagnostic[],
): CompactDiagnostic[] {
  const counts = new Map<string, number>();
  for (const diag of before) {
    const key = diagnosticKey(diag);
    counts.set(key, (counts.get(key) ?? 0) + 1);
  }
  const added: CompactDiagnostic[] = [];
  for (const diag of after) {
    const key = diagnosticKey(diag);
    const remaining = counts.get(key) ?? 0;
    if (remaining > 0) {
      counts.set(key, remaining - 1);
      continue;
    }
    added.push(diag);
    if (added.length >= MAX_NEW_DIAGNOSTICS) break;
  }
  return added;
}
