// FILE: browserRelay.ts
// Purpose: The in-app browser of a desktop app, used by agents on a connected host: the host
//          streams tool calls to the app, and the app answers them.
// Layer: Shared RPC contracts
// Exports: BrowserRelay* schemas

import { Schema } from "effect";

import { ThreadId } from "./baseSchemas";

/** A workspace file of the host for `browser_upload`. */
export const BrowserRelayFile = Schema.Struct({
  name: Schema.String,
  /** Base64. */
  data: Schema.String,
});
export type BrowserRelayFile = typeof BrowserRelayFile.Type;

export const BrowserRelayRequest = Schema.Struct({
  type: Schema.Literal("request"),
  requestId: Schema.String,
  threadId: ThreadId,
  tool: Schema.String,
  arguments: Schema.Record(Schema.String, Schema.Unknown),
  files: Schema.optionalKey(Schema.Array(BrowserRelayFile)),
});
export type BrowserRelayRequest = typeof BrowserRelayRequest.Type;

export const BrowserRelayCancel = Schema.Struct({
  type: Schema.Literal("cancel"),
  requestId: Schema.String,
});

export const BrowserRelayEvent = Schema.Union([BrowserRelayRequest, BrowserRelayCancel]);
export type BrowserRelayEvent = typeof BrowserRelayEvent.Type;

/** What the browser says: the tool's result, or a `BrowserAutomationError`. */
export type BrowserRelayOutcome = { readonly result: unknown } | { readonly error: unknown };

export const BrowserRelayAnswerInput = Schema.Struct({
  requestId: Schema.String,
  result: Schema.optionalKey(Schema.Unknown),
  error: Schema.optionalKey(Schema.Unknown),
});
export type BrowserRelayAnswerInput = typeof BrowserRelayAnswerInput.Type;

export const BrowserRelayAnswerResult = Schema.Struct({
  /** False when nobody waits for this answer any more. */
  accepted: Schema.Boolean,
});
export type BrowserRelayAnswerResult = typeof BrowserRelayAnswerResult.Type;
