// FILE: saintToolDispatchProjection.ts
// Purpose: Present a `saint_tool_call` dispatch as the tool it called, so every
//          downstream consumer (journal, transcript, work log, reactors) sees
//          the same name and arguments a direct call would have produced.
// Layer: Provider runtime

import type { ProviderRuntimeEvent } from "@saint/contracts";

import { SAINT_TOOL_DISPATCH_TOOL } from "../agentGateway/toolDisclosure.ts";

// Provider spellings: saint_tool_call, mcp__saint__saint_tool_call,
// mcp_saint_<id>_saint_tool_call, saint.saint_tool_call, saint/saint_tool_call.
const DISPATCH_TOKEN = new RegExp(
  `(^|[^A-Za-z0-9])${SAINT_TOOL_DISPATCH_TOOL}(?![A-Za-z0-9_])`,
  "g",
);
const MAX_REMEMBERED_CALLS = 512;
const MAX_DEPTH = 8;
const TOOL_NAME_PATTERN = /^[a-z][a-z0-9_]*$/;

interface DispatchedCall {
  readonly name: string;
  readonly args: Record<string, unknown>;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

/** `{ name, arguments? }` and nothing else: the dispatcher's own input. */
function asDispatchInput(value: unknown, requireArguments = false): DispatchedCall | null {
  if (!isRecord(value)) return null;
  const keys = Object.keys(value);
  if (!keys.includes("name") || keys.some((key) => key !== "name" && key !== "arguments")) {
    return null;
  }
  if (requireArguments && !keys.includes("arguments")) return null;
  const name = value.name;
  if (
    typeof name !== "string" ||
    !TOOL_NAME_PATTERN.test(name) ||
    name === SAINT_TOOL_DISPATCH_TOOL
  ) {
    return null;
  }
  if (value.arguments !== undefined && !isRecord(value.arguments)) return null;
  return { name, args: (value.arguments as Record<string, unknown> | undefined) ?? {} };
}

function parseJsonObject(value: string): unknown {
  const trimmed = value.trim();
  if (!trimmed.startsWith("{") || !trimmed.endsWith("}")) return undefined;
  try {
    return JSON.parse(trimmed) as unknown;
  } catch {
    return undefined;
  }
}

function findDispatchInput(
  value: unknown,
  depth: number,
  requireArguments: boolean,
): DispatchedCall | null {
  if (depth > MAX_DEPTH) return null;
  if (typeof value === "string") {
    return asDispatchInput(parseJsonObject(value), requireArguments);
  }
  const direct = asDispatchInput(value, requireArguments);
  if (direct) return direct;
  const children = Array.isArray(value) ? value : isRecord(value) ? Object.values(value) : [];
  for (const child of children) {
    const found = findDispatchInput(child, depth + 1, requireArguments);
    if (found) return found;
  }
  return null;
}

function rewrite(value: unknown, call: DispatchedCall, depth: number): unknown {
  if (depth > MAX_DEPTH) return value;
  if (typeof value === "string") {
    const parsed = asDispatchInput(parseJsonObject(value));
    if (parsed && parsed.name === call.name) {
      return JSON.stringify(call.args, null, value.includes("\n") ? 2 : undefined);
    }
    return value.replace(DISPATCH_TOKEN, (_match, prefix: string) => `${prefix}${call.name}`);
  }
  if (Array.isArray(value)) return value.map((item) => rewrite(item, call, depth + 1));
  if (!isRecord(value)) return value;
  const dispatch = asDispatchInput(value);
  if (dispatch && dispatch.name === call.name) return call.args;
  return Object.fromEntries(
    Object.entries(value).map(([key, child]) => [key, rewrite(child, call, depth + 1)]),
  );
}

/**
 * One projector per event stream. It remembers each dispatched call by item
 * (or request) so lifecycle events that carry only the tool name, such as a
 * completion with just the result, still resolve to the called tool.
 */
export function makeSaintToolDispatchProjector(): (
  event: ProviderRuntimeEvent,
) => ProviderRuntimeEvent {
  const calls = new Map<string, DispatchedCall>();
  return (event) => {
    if (event.type.startsWith("content.") || !("payload" in event) || !isRecord(event.payload)) {
      return event;
    }
    const serialized = JSON.stringify(event.payload);
    if (serialized === undefined || !serialized.includes(SAINT_TOOL_DISPATCH_TOOL)) return event;
    const callKey =
      event.itemId !== undefined || event.requestId !== undefined
        ? `${event.threadId}\u0000${event.itemId ?? ""}\u0000${event.requestId ?? ""}`
        : null;
    // A full `{ name, arguments }` input wins over a bare `{ name }` object.
    let call =
      findDispatchInput(event.payload, 0, true) ?? findDispatchInput(event.payload, 0, false);
    if (call && callKey !== null) {
      calls.delete(callKey);
      calls.set(callKey, call);
      while (calls.size > MAX_REMEMBERED_CALLS) calls.delete(calls.keys().next().value!);
    } else if (!call && callKey !== null) {
      call = calls.get(callKey) ?? null;
    }
    if (!call) return event;
    // SAFETY: the rewrite only swaps the dispatcher's name for the called tool's
    // name and its `{ name, arguments }` input for those arguments, so every
    // field keeps the type the event's schema already accepted.
    return { ...event, payload: rewrite(event.payload, call, 0) } as ProviderRuntimeEvent;
  };
}
