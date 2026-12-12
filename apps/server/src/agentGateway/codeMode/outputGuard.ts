// FILE: outputGuard.ts
// Purpose: Caps inline `saint_api_execute` return payloads to 4 KiB so large
//          intermediate or unfiltered responses never flood the LLM context.
//          Payloads exceeding the cap automatically spill into Saint's Ledger
//          (when available) and return a compact shape summary + handle.
// Layer: Agent gateway Code Mode

import { Effect } from "effect";

import type { LedgerShape } from "../../ledger/Services/Ledger.ts";

export const CODE_MODE_MAX_INLINE_BYTES = 4_096;
export const CODE_MODE_PREVIEW_CHARS = 1_800;

export interface CodeModeGuardedOutput {
  readonly ok: true;
  readonly rpcCalls: number;
  readonly durationMs: number;
  readonly result?: unknown;
  readonly truncated?: true;
  readonly totalBytes?: number;
  readonly totalLines?: number;
  readonly ledgerHandle?: string;
  readonly shape?: string;
  readonly preview?: string;
  readonly hint?: string;
  readonly logs?: ReadonlyArray<string>;
}

function summarizeValueShape(value: unknown): string {
  if (value === null) return "null";
  if (value === undefined) return "undefined";
  if (Array.isArray(value)) {
    if (value.length === 0) return "Array(0)";
    const sample = value[0];
    if (sample !== null && typeof sample === "object" && !Array.isArray(sample)) {
      const keys = Object.keys(sample as Record<string, unknown>).slice(0, 10);
      const suffix = Object.keys(sample as Record<string, unknown>).length > 10 ? ", ..." : "";
      return `Array(${value.length}) of { ${keys.join(", ")}${suffix} }`;
    }
    return `Array(${value.length}) of ${typeof sample}`;
  }
  if (typeof value === "object") {
    const entries = Object.entries(value as Record<string, unknown>);
    const parts = entries.slice(0, 10).map(([key, child]) => {
      if (Array.isArray(child)) return `${key}: Array(${child.length})`;
      if (child !== null && typeof child === "object") return `${key}: {...}`;
      return `${key}: ${child === null ? "null" : typeof child}`;
    });
    const suffix = entries.length > 10 ? ", ..." : "";
    return `{ ${parts.join(", ")}${suffix} }`;
  }
  return typeof value;
}

export function guardCodeModeOutput(input: {
  readonly value: unknown;
  readonly logs: ReadonlyArray<string>;
  readonly rpcCalls: number;
  readonly durationMs: number;
  readonly createdBy: string;
  readonly hasUntrustedConnectorCalls: boolean;
  readonly ledger?: LedgerShape | undefined;
  readonly maxInlineBytes?: number | undefined;
}): Effect.Effect<CodeModeGuardedOutput> {
  return Effect.gen(function* () {
    const maxInlineBytes = input.maxInlineBytes ?? CODE_MODE_MAX_INLINE_BYTES;
    const logsField = input.logs.length > 0 ? { logs: input.logs } : {};

    if (input.value === undefined) {
      return {
        ok: true as const,
        rpcCalls: input.rpcCalls,
        durationMs: input.durationMs,
        result: null,
        ...logsField,
      };
    }

    const compactJson = JSON.stringify(input.value) ?? "null";
    const totalBytes = Buffer.byteLength(compactJson, "utf8");

    if (totalBytes <= maxInlineBytes) {
      return {
        ok: true as const,
        rpcCalls: input.rpcCalls,
        durationMs: input.durationMs,
        result: input.value,
        ...logsField,
      };
    }

    const prettyJson = JSON.stringify(input.value, null, 2) ?? compactJson;
    const totalLines = prettyJson.split("\n").length;
    let ledgerHandle: string | undefined;

    if (input.ledger) {
      const stored = yield* input.ledger
        .putHandle({
          kind: "code",
          content: prettyJson,
          mime: "application/json",
          provenance: "tool-output",
          taint: input.hasUntrustedConnectorCalls ? "untrusted" : "trusted",
          createdBy: input.createdBy,
        })
        .pipe(Effect.catch(() => Effect.succeed(undefined)));
      if (stored) {
        ledgerHandle = stored;
      }
    }

    const preview =
      prettyJson.length <= CODE_MODE_PREVIEW_CHARS
        ? prettyJson
        : `${prettyJson.slice(0, CODE_MODE_PREVIEW_CHARS)}\n…`;

    return {
      ok: true as const,
      rpcCalls: input.rpcCalls,
      durationMs: input.durationMs,
      truncated: true as const,
      totalBytes,
      totalLines,
      ...(ledgerHandle ? { ledgerHandle } : {}),
      shape: summarizeValueShape(input.value),
      preview,
      hint: ledgerHandle
        ? `Result exceeded ${maxInlineBytes} bytes and was stored in Ledger (${ledgerHandle}, ${totalLines} lines). Narrow/aggregate fields in saint_api_execute or read slices with api.saint.flow.get({ handle: "${ledgerHandle}", fromLine: 1, toLine: 120 }).`
        : `Result exceeded ${maxInlineBytes} bytes. Filter or project only the needed fields inside saint_api_execute before returning.`,
      ...logsField,
    };
  });
}
