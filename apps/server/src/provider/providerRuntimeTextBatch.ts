import type { ProviderRuntimeEvent } from "@saint/contracts";

export const PROVIDER_RUNTIME_TEXT_BATCH_WINDOW_MS = 25;
export const PROVIDER_RUNTIME_TEXT_BATCH_MAX_BYTES = 32 * 1024;
export const PROVIDER_RUNTIME_TEXT_BATCH_MAX_EVENTS = 256;

export type BatchableTextRuntimeEvent = Extract<
  ProviderRuntimeEvent,
  { readonly type: "content.delta" }
>;

const EVENT_KEYS = new Set([
  "type",
  "eventId",
  "provider",
  "providerInstanceId",
  "threadId",
  "createdAt",
  "turnId",
  "parentTurnId",
  "itemId",
  "requestId",
  "lifecycleGeneration",
  "providerRefs",
  "raw",
  "payload",
]);
const PAYLOAD_KEYS = new Set(["streamKind", "delta", "contentIndex", "summaryIndex"]);
const REF_KEYS = new Set([
  "providerThreadId",
  "providerParentThreadId",
  "providerTurnId",
  "parentProviderTurnId",
  "providerItemId",
  "providerRequestId",
]);
const RAW_KEYS = new Set(["source", "method", "messageType", "payload"]);

const SAME_RECORD_KEYS_MATCH = (
  first: object | undefined,
  next: object | undefined,
  keys: ReadonlyArray<string>,
): boolean => {
  if (first === next) return true;
  if (first === undefined || next === undefined) return false;
  for (const key of keys) {
    const firstHas = Object.hasOwn(first, key);
    const nextHas = Object.hasOwn(next, key);
    if (firstHas !== nextHas) return false;
    if (
      firstHas &&
      (first as Record<string, unknown>)[key] !== (next as Record<string, unknown>)[key]
    ) {
      return false;
    }
  }
  return true;
};

const COMPARABLE_EVENT_KEYS = [
  "type",
  "provider",
  "providerInstanceId",
  "threadId",
  "turnId",
  "parentTurnId",
  "itemId",
  "requestId",
  "lifecycleGeneration",
] as const;
const COMPARABLE_PAYLOAD_KEYS = ["streamKind", "contentIndex", "summaryIndex"] as const;
const COMPARABLE_REF_KEYS = [
  "providerThreadId",
  "providerParentThreadId",
  "providerTurnId",
  "parentProviderTurnId",
  "providerItemId",
  "providerRequestId",
] as const;
const COMPARABLE_RAW_KEYS = ["source", "method", "messageType"] as const;

const knownKeys = (value: object, allowed: ReadonlySet<string>) => {
  for (const key of Object.keys(value)) {
    if (!allowed.has(key)) return false;
  }
  return true;
};

const emptyPlainRecord = (value: unknown) => {
  if (value === null || typeof value !== "object") return false;
  const prototype = Object.getPrototypeOf(value);
  return (
    (prototype === Object.prototype || prototype === null) && Reflect.ownKeys(value).length === 0
  );
};

const BATCHABLE_STREAM_KINDS = new Set([
  "assistant_text",
  "reasoning_text",
  "reasoning_summary_text",
  "command_output",
  "file_change_output",
]);

/** Unknown metadata can encode ordering/segmentation semantics: never discard it. */
export function isBatchableAssistantText(
  event: ProviderRuntimeEvent,
): event is BatchableTextRuntimeEvent {
  return (
    event.type === "content.delta" &&
    BATCHABLE_STREAM_KINDS.has(event.payload.streamKind) &&
    event.turnId !== undefined &&
    knownKeys(event, EVENT_KEYS) &&
    knownKeys(event.payload, PAYLOAD_KEYS) &&
    (event.providerRefs === undefined || knownKeys(event.providerRefs, REF_KEYS)) &&
    (event.raw === undefined ||
      (knownKeys(event.raw, RAW_KEYS) && emptyPlainRecord(event.raw.payload)))
  );
}

/** Stable map key isolating concurrent streaming threads/turns/items/stream kinds. */
export function assistantTextBatchKey(event: BatchableTextRuntimeEvent): string {
  return `${event.threadId}\0${event.turnId ?? ""}\0${event.itemId ?? ""}\0${event.payload.streamKind}`;
}

export function compatibleAssistantText(
  first: BatchableTextRuntimeEvent,
  next: ProviderRuntimeEvent,
): next is BatchableTextRuntimeEvent {
  if (!isBatchableAssistantText(next) || first.eventId === next.eventId) return false;
  if (!SAME_RECORD_KEYS_MATCH(first, next, COMPARABLE_EVENT_KEYS)) return false;
  if (!SAME_RECORD_KEYS_MATCH(first.payload, next.payload, COMPARABLE_PAYLOAD_KEYS)) return false;
  if (Object.hasOwn(first, "providerRefs") !== Object.hasOwn(next, "providerRefs")) return false;
  if (!SAME_RECORD_KEYS_MATCH(first.providerRefs, next.providerRefs, COMPARABLE_REF_KEYS)) {
    return false;
  }
  if (Object.hasOwn(first, "raw") !== Object.hasOwn(next, "raw")) return false;
  if (first.raw === next.raw) return true;
  if (first.raw === undefined || next.raw === undefined) return false;
  if (!SAME_RECORD_KEYS_MATCH(first.raw, next.raw, COMPARABLE_RAW_KEYS)) return false;
  return Object.getPrototypeOf(first.raw.payload) === Object.getPrototypeOf(next.raw.payload);
}
