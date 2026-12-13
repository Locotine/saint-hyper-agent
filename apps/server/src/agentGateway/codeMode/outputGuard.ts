// FILE: outputGuard.ts
// Purpose: Caps inline `saint_api_execute` return payloads to 4 KiB so large
//          intermediate or unfiltered responses never flood the LLM context.
//          Payloads exceeding the cap automatically spill into Saint's Ledger
//          (when available) and return a compact shape summary + handle.
// Layer: Agent gateway Code Mode

import { Effect } from "effect";

import type { LedgerShape } from "../../ledger/Services/Ledger.ts";

export const CODE_MODE_MAX_INLINE_BYTES = 8_192;
export const CODE_MODE_PREVIEW_CHARS = 1_800;

export interface CodeModeGuardedOutput {
  readonly ok: true;
  readonly rpcCalls: number;
  readonly durationMs: number;
  readonly result?: unknown;
  readonly compactedStrings?: true;
  readonly originalBytes?: number;
  readonly truncated?: true;
  readonly totalBytes?: number;
  readonly totalLines?: number;
  readonly ledgerHandle?: string;
  readonly shape?: string;
  readonly preview?: string;
  readonly hint?: string;
  readonly logs?: ReadonlyArray<string>;
}

const COMPACT_STRING_TRIGGER_CHARS = 240;
const COMPACT_STRING_HEAD_CHARS = 120;
const COMPACT_STRING_TAIL_CHARS = 60;

function compactLongStrings(
  value: unknown,
  depth = 0,
): { readonly value: unknown; readonly clippedCount: number } {
  if (depth > 16 || value === null || value === undefined) {
    return { value, clippedCount: 0 };
  }
  if (typeof value === "string") {
    if (value.length <= COMPACT_STRING_TRIGGER_CHARS) {
      return { value, clippedCount: 0 };
    }
    const omitted = value.length - COMPACT_STRING_HEAD_CHARS - COMPACT_STRING_TAIL_CHARS;
    return {
      value: `${value.slice(0, COMPACT_STRING_HEAD_CHARS)}…[+${omitted}c]…${value.slice(-COMPACT_STRING_TAIL_CHARS)}`,
      clippedCount: 1,
    };
  }
  if (Array.isArray(value)) {
    let clippedCount = 0;
    const next = value.map((item) => {
      const child = compactLongStrings(item, depth + 1);
      clippedCount += child.clippedCount;
      return child.value;
    });
    return { value: next, clippedCount };
  }
  if (typeof value === "object") {
    let clippedCount = 0;
    const out: Record<string, unknown> = {};
    for (const [key, item] of Object.entries(value as Record<string, unknown>)) {
      const child = compactLongStrings(item, depth + 1);
      clippedCount += child.clippedCount;
      out[key] = child.value;
    }
    return { value: out, clippedCount };
  }
  return { value, clippedCount: 0 };
}

function summarizeArrayElementKeys(items: ReadonlyArray<unknown>): string {
  if (items.length === 0) return "";
  const sample = items[0];
  if (sample !== null && typeof sample === "object" && !Array.isArray(sample)) {
    const allKeys = Object.keys(sample as Record<string, unknown>);
    const keys = allKeys.slice(0, 8);
    const suffix = allKeys.length > 8 ? ", ..." : "";
    return `<{ ${keys.join(", ")}${suffix} }>`;
  }
  return `<${sample === null ? "null" : typeof sample}>`;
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
      if (Array.isArray(child)) {
        return `${key}: Array(${child.length})${summarizeArrayElementKeys(child)}`;
      }
      if (child !== null && typeof child === "object") {
        const subKeys = Object.keys(child as Record<string, unknown>).slice(0, 6);
        const subSuffix = Object.keys(child as Record<string, unknown>).length > 6 ? ", ..." : "";
        return `${key}: { ${subKeys.join(", ")}${subSuffix} }`;
      }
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

    // Before discarding structure into a truncated spillover, clip only verbose
    // string blobs (>180 chars) while preserving 100% of IDs, keys, statuses,
    // numbers, and short summaries. Full uncompacted JSON stays in Ledger.
    const compacted = compactLongStrings(input.value);
    if (compacted.clippedCount > 0) {
      const compactedJson = JSON.stringify(compacted.value) ?? "null";
      const compactedBytes = Buffer.byteLength(compactedJson, "utf8");
      if (compactedBytes <= maxInlineBytes) {
        return {
          ok: true as const,
          rpcCalls: input.rpcCalls,
          durationMs: input.durationMs,
          result: compacted.value,
          compactedStrings: true as const,
          originalBytes: totalBytes,
          ...(ledgerHandle ? { ledgerHandle } : {}),
          hint: ledgerHandle
            ? `Strings >${COMPACT_STRING_TRIGGER_CHARS} chars were middle-clipped to fit inline (full lossless JSON stored in ${ledgerHandle}). Never guess omitted text; if you need the full text of a clipped field, project that specific field in saint_api_execute.`
            : `Strings >${COMPACT_STRING_TRIGGER_CHARS} chars were middle-clipped to fit inline. Never guess omitted text; project the specific field in saint_api_execute if full text is needed.`,
          ...logsField,
        };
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
        ? `Result exceeded ${maxInlineBytes} bytes and was stored in Ledger (${ledgerHandle}, ${totalLines} lines). Prefer one filtered saint_api_execute call that projects only the needed fields (see shape above) instead of paging this handle repeatedly with saint_get.`
        : `Result exceeded ${maxInlineBytes} bytes. Project/filter only the needed fields inside saint_api_execute before returning.`,
      ...logsField,
    };
  });
}
