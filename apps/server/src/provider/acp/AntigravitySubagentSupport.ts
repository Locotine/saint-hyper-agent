// FILE: AntigravitySubagentSupport.ts
// Purpose: Antigravity (`agy acp`) subagent collab-card enrichment and recursive `transcript.jsonl` child/nested streamer.
// Layer: Provider ACP support
// Exports: Antigravity subagent metadata helpers and recursive transcript tailer.

import * as nodeFs from "node:fs/promises";
import * as nodeOs from "node:os";
import * as nodePath from "node:path";

import {
  type EventId,
  type ProviderRuntimeEvent,
  RuntimeItemId,
  RuntimeTaskId,
  type ThreadId,
  TurnId,
} from "@saint/contracts";
import { Effect } from "effect";

import { ACP_SUBAGENT_TOOL_KIND } from "./AcpAdapterSupport.ts";
import {
  makeAcpAssistantItemEvent,
  makeAcpContentDeltaEvent,
  makeAcpTokenUsageEvent,
  makeAcpToolCallEvent,
} from "./AcpCoreRuntimeEvents.ts";
import type { AcpToolCallState } from "./AcpRuntimeModel.ts";
import { buildAntigravityPromptUsageSnapshot } from "./AntigravityAcpSupport.ts";

const PROVIDER = "antigravity" as const;
const MAX_SUBAGENT_NESTING_DEPTH = 4;
const DEFAULT_POLL_INTERVAL_MS = 220;

interface AcpEventStamp {
  readonly eventId: EventId;
  readonly createdAt: string;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function trimNonEmpty(value: unknown): string | undefined {
  return typeof value === "string" && value.trim().length > 0 ? value.trim() : undefined;
}

function parseMaybeJsonValue(value: unknown): unknown {
  if (typeof value !== "string") {
    return value;
  }
  const trimmed = value.trim();
  if (
    (trimmed.startsWith("{") && trimmed.endsWith("}")) ||
    (trimmed.startsWith("[") && trimmed.endsWith("]")) ||
    (trimmed.startsWith('"') && trimmed.endsWith('"')) ||
    trimmed === "true" ||
    trimmed === "false" ||
    /^-?\d+(?:\.\d+)?$/u.test(trimmed)
  ) {
    try {
      return JSON.parse(trimmed);
    } catch {
      return value;
    }
  }
  return value;
}

function decodeTranscriptToolArgs(rawArgs: unknown): Record<string, unknown> {
  if (!isRecord(rawArgs)) {
    return {};
  }
  const decoded: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(rawArgs)) {
    decoded[key] = parseMaybeJsonValue(value);
  }
  return decoded;
}

export function extractAntigravityToolOutputTextForSubagent(toolCall: AcpToolCallState): string {
  const parts: string[] = [];
  if (typeof toolCall.detail === "string" && toolCall.detail.trim().length > 0) {
    parts.push(toolCall.detail);
  }
  const rawOutput = toolCall.data.rawOutput;
  if (typeof rawOutput === "string") {
    parts.push(rawOutput);
  } else if (isRecord(rawOutput)) {
    for (const key of ["output", "result", "message", "text", "summary", "status"]) {
      const value = rawOutput[key];
      if (typeof value === "string" && value.trim().length > 0) {
        parts.push(value);
      }
    }
    for (const key of ["conversationId", "conversation_id", "ConversationId"]) {
      const value = rawOutput[key];
      if (typeof value === "string" && value.trim().length > 0) {
        parts.push(`conversationId=${value}`);
      }
    }
  }
  const content = Array.isArray(toolCall.data.content) ? toolCall.data.content : [];
  for (const entry of content) {
    if (isRecord(entry)) {
      if (typeof entry.text === "string") {
        parts.push(entry.text);
      } else if (isRecord(entry.content) && typeof entry.content.text === "string") {
        parts.push(entry.content.text);
      }
    }
  }
  return parts.join("\n");
}

export function extractConversationIdFromText(text: string): string | undefined {
  if (!text) return undefined;
  const match =
    /conversation[\s_]*id\s*[:=]\s*["']?([0-9a-fA-F]{8}-[0-9a-fA-F-]{27}|[A-Za-z0-9_-]{3,})["']?/iu.exec(
      text,
    );
  return match?.[1]?.trim() || undefined;
}

export function extractAntigravitySubagentConversationId(
  toolCall: AcpToolCallState,
): string | undefined {
  const rawOutput = toolCall.data.rawOutput;
  if (isRecord(rawOutput)) {
    for (const key of ["conversationId", "conversation_id", "ConversationId"]) {
      const value = trimNonEmpty(rawOutput[key]);
      if (value) return value;
    }
  }
  return extractConversationIdFromText(extractAntigravityToolOutputTextForSubagent(toolCall));
}

export interface AntigravitySubagentInvocationMeta {
  readonly subagentId: string;
  readonly nickname?: string | undefined;
  readonly role?: string | undefined;
  readonly model?: string | undefined;
  readonly prompt?: string | undefined;
  readonly isBackground: boolean;
  readonly conversationId?: string | undefined;
}

export function parseAntigravitySubagentInvocationMeta(input: {
  readonly subagentId: string;
  readonly rawInput: unknown;
  readonly title?: string | undefined;
  readonly isBackground: boolean;
  readonly conversationId?: string | undefined;
}): AntigravitySubagentInvocationMeta {
  const record = isRecord(input.rawInput) ? input.rawInput : undefined;
  const roleName =
    trimNonEmpty(record?.Role) ?? trimNonEmpty(record?.description) ?? trimNonEmpty(record?.name);
  const typeName =
    trimNonEmpty(record?.TypeName) ??
    trimNonEmpty(record?.subagent_type) ??
    trimNonEmpty(record?.agent_type);
  const rawModel = trimNonEmpty(record?.Model) ?? trimNonEmpty(record?.model);
  const model = rawModel && rawModel.toLowerCase() !== "inherit" ? rawModel : undefined;
  const prompt =
    trimNonEmpty(record?.Prompt) ?? trimNonEmpty(record?.prompt) ?? trimNonEmpty(record?.brief);

  return {
    subagentId: input.subagentId,
    ...(roleName ? { nickname: roleName } : {}),
    ...(typeName ? { role: typeName } : {}),
    ...(model ? { model } : {}),
    ...(prompt ? { prompt } : {}),
    isBackground: input.isBackground,
    ...(input.conversationId ? { conversationId: input.conversationId } : {}),
  };
}

/**
 * Enriches an Antigravity `invoke_subagent` `AcpToolCallState` with canonical
 * `collab_agent_tool_call` receiver metadata so `ProviderRuntimeIngestion`
 * materializes a child thread (`subagent:<parent>:<subagentId>`) and the web
 * `SubagentRunCard` + Composer strip render it identically to Claude/Codex/Devin.
 */
export function enrichAntigravitySubagentToolCall(input: {
  readonly toolCall: AcpToolCallState;
  readonly subagentId: string;
  readonly isBackground: boolean;
  readonly conversationId?: string | undefined;
}): AcpToolCallState {
  const meta = parseAntigravitySubagentInvocationMeta({
    subagentId: input.subagentId,
    rawInput: input.toolCall.data.rawInput,
    title: input.toolCall.title,
    isBackground: input.isBackground,
    conversationId: input.conversationId,
  });

  const receiverAgent: Record<string, unknown> = {
    providerThreadId: meta.subagentId,
    ...(meta.conversationId ? { agentId: meta.conversationId } : {}),
    ...(meta.nickname ? { agentNickname: meta.nickname } : {}),
    ...(meta.role ? { agentRole: meta.role } : {}),
    ...(meta.model ? { model: meta.model, modelIsRequestedHint: true } : {}),
    background: meta.isBackground,
    ...(meta.prompt ? { prompt: meta.prompt } : {}),
  };

  const terminalNonBackgroundStatus =
    input.toolCall.status === "failed"
      ? "failed"
      : input.toolCall.status === "completed" && !meta.isBackground
        ? "completed"
        : undefined;

  return {
    ...input.toolCall,
    kind: ACP_SUBAGENT_TOOL_KIND,
    title: meta.nickname ?? input.toolCall.title ?? "Subagent",
    data: {
      ...input.toolCall.data,
      kind: ACP_SUBAGENT_TOOL_KIND,
      tool: "task",
      receiverThreadId: meta.subagentId,
      threadId: meta.subagentId,
      ...(meta.conversationId ? { agentId: meta.conversationId } : {}),
      ...(meta.nickname ? { nickname: meta.nickname, agentNickname: meta.nickname } : {}),
      ...(meta.role ? { agentType: meta.role, agentRole: meta.role } : {}),
      ...(meta.model ? { model: meta.model, modelIsRequestedHint: true } : {}),
      ...(meta.prompt ? { prompt: meta.prompt, task: meta.prompt } : {}),
      ...(meta.isBackground ? { background: true } : {}),
      receiverThreadIds: [meta.subagentId],
      receiverAgents: [receiverAgent],
      ...(terminalNonBackgroundStatus
        ? {
            agentsStates: {
              [meta.subagentId]: {
                status: terminalNonBackgroundStatus,
              },
            },
          }
        : {}),
    },
  };
}

export function extractAntigravitySendMessageRecipient(
  toolCall: AcpToolCallState,
): string | undefined {
  const rawTool = typeof toolCall.data.tool === "string" ? toolCall.data.tool : "";
  const title = (rawTool || toolCall.title || "").trim().toLowerCase();
  if (!title.includes("send_message")) {
    return undefined;
  }
  const rawInput = isRecord(toolCall.data.rawInput) ? toolCall.data.rawInput : undefined;
  return trimNonEmpty(rawInput?.Recipient) ?? trimNonEmpty(rawInput?.recipient);
}

export function unwrapAntigravityTranscriptUserBrief(rawContent: string): string | undefined {
  let text = rawContent.trim();
  if (!text) return undefined;
  const userReqMatch = /<USER_REQUEST>([\s\S]*?)<\/USER_REQUEST>/iu.exec(text);
  if (userReqMatch?.[1] !== undefined) {
    text = userReqMatch[1];
  }
  text = text.replace(/<saint_host_context>[\s\S]*?<\/saint_host_context>/giu, "").trim();
  if (!text || /^<SYSTEM_MESSAGE>[\s\S]*<\/SYSTEM_MESSAGE>$/iu.test(text)) {
    return undefined;
  }
  return text;
}

async function resolveAntigravityTranscriptPaths(input: {
  readonly conversationId: string;
  readonly homeDir?: string | undefined;
  readonly geminiConfigDir?: string | undefined;
}): Promise<{ readonly compactPath: string; readonly fullPath: string } | undefined> {
  const convId = input.conversationId.trim();
  if (!convId || /[/\\]/u.test(convId) || convId.includes("..")) {
    return undefined;
  }
  const candidates: string[] = [];
  const explicitGeminiDir = input.geminiConfigDir?.trim();
  if (explicitGeminiDir) {
    candidates.push(explicitGeminiDir);
  }
  const explicitHomeDir = input.homeDir?.trim();
  if (explicitHomeDir) {
    candidates.push(nodePath.join(explicitHomeDir, ".gemini"));
  }
  const osHomeGemini = nodePath.join(nodeOs.homedir(), ".gemini");
  if (!candidates.includes(osHomeGemini)) {
    candidates.push(osHomeGemini);
  }

  for (const configRoot of candidates) {
    const logsDir = nodePath.join(
      configRoot,
      "antigravity-cli",
      "brain",
      convId,
      ".system_generated",
      "logs",
    );
    const compactPath = nodePath.join(logsDir, "transcript.jsonl");
    try {
      await nodeFs.stat(compactPath);
      return {
        compactPath,
        fullPath: nodePath.join(logsDir, "transcript_full.jsonl"),
      };
    } catch {
      // Try next candidate root.
    }
  }
  const fallbackRoot = candidates[0] ?? osHomeGemini;
  const fallbackLogsDir = nodePath.join(
    fallbackRoot,
    "antigravity-cli",
    "brain",
    convId,
    ".system_generated",
    "logs",
  );
  return {
    compactPath: nodePath.join(fallbackLogsDir, "transcript.jsonl"),
    fullPath: nodePath.join(fallbackLogsDir, "transcript_full.jsonl"),
  };
}

async function readCompleteJsonlLines(filePath: string): Promise<ReadonlyArray<string>> {
  let raw: string;
  try {
    raw = await nodeFs.readFile(filePath, "utf8");
  } catch {
    return [];
  }
  if (!raw) return [];
  const endsWithNewline = raw.endsWith("\n");
  const lines = raw.split(/\r?\n/u);
  if (!endsWithNewline) {
    // Drop a potentially half-written trailing line; next poll picks it up once flushed.
    lines.pop();
  }
  return lines.filter((line) => line.trim().length > 0);
}

async function readFullTranscriptLineAt(
  fullPath: string,
  lineIndex: number,
): Promise<Record<string, unknown> | undefined> {
  const lines = await readCompleteJsonlLines(fullPath);
  const line = lines[lineIndex];
  if (!line) return undefined;
  try {
    const parsed: unknown = JSON.parse(line);
    return isRecord(parsed) ? parsed : undefined;
  } catch {
    return undefined;
  }
}

function classifyTranscriptToolKind(toolName: string): {
  readonly kind: string;
  readonly title: string;
} {
  const normalized = toolName.trim().toLowerCase();
  if (normalized === "invoke_subagent") {
    return { kind: ACP_SUBAGENT_TOOL_KIND, title: "Subagent task" };
  }
  if (normalized === "run_command") {
    return { kind: "execute", title: "Run command" };
  }
  if (
    normalized === "read_file" ||
    normalized.endsWith("saint_code_read") ||
    normalized.endsWith("saint_repo_map")
  ) {
    return { kind: "read", title: `Read (${toolName})` };
  }
  if (
    normalized === "edit_file" ||
    normalized === "write_file" ||
    normalized.endsWith("saint_patch_lines") ||
    normalized.endsWith("saint_patch_symbol") ||
    normalized.endsWith("saint_patch_json") ||
    normalized.endsWith("saint_write_file") ||
    normalized.endsWith("saint_replace_in_files")
  ) {
    return { kind: "edit", title: `Edit (${toolName})` };
  }
  if (normalized === "search_web") {
    return { kind: "fetch", title: "Web search" };
  }
  if (normalized.endsWith("saint_code_search")) {
    return { kind: "search", title: "Code search" };
  }
  return { kind: "other", title: `Run ${toolName}` };
}

function summarizeTranscriptToolDetail(
  toolName: string,
  args: Record<string, unknown>,
): string | undefined {
  return (
    trimNonEmpty(args.toolSummary) ??
    trimNonEmpty(args.CommandLine) ??
    trimNonEmpty(args.Path) ??
    trimNonEmpty(args.path) ??
    trimNonEmpty(args.query) ??
    trimNonEmpty(args.Role) ??
    (Object.keys(args).length > 0 ? toolName : undefined)
  );
}

function stripGenericTimestampHeader(rawContent: string): string {
  return rawContent
    .replace(/^Created At:[^\r\n]*\r?\n/iu, "")
    .replace(/^Completed At:[^\r\n]*\r?\n/iu, "")
    .trim();
}

interface PendingChildToolCall {
  readonly toolName: string;
  readonly itemId: string;
  readonly args: Record<string, unknown>;
  readonly nestedSubagentId?: string | undefined;
}

export interface AntigravitySubagentPollerCallbacks {
  readonly threadId: ThreadId;
  readonly rootProviderParentId: string;
  readonly homeDir?: string | undefined;
  readonly geminiConfigDir?: string | undefined;
  readonly pollIntervalMs?: number | undefined;
  readonly makeEventStamp: () => Effect.Effect<AcpEventStamp>;
  readonly emitEvent: (event: ProviderRuntimeEvent) => Effect.Effect<void>;
  readonly onRootSubagentSettled?: (
    subagentId: string,
    status: "completed" | "failed",
  ) => Effect.Effect<void>;
}

/**
 * Tails `<configRoot>/antigravity-cli/brain/<conversationId>/.system_generated/logs/transcript.jsonl`
 * for a spawned Antigravity subagent and recursively tails any nested `invoke_subagent`
 * children it spawns, projecting live briefs, thinking, tool calls, token usage, and
 * assistant messages onto Saint's subagent thread tree.
 */
export function pollAntigravitySubagentTranscript(input: {
  readonly callbacks: AntigravitySubagentPollerCallbacks;
  readonly subagentId: string;
  readonly launcherProviderRefs?: ProviderRuntimeEvent["providerRefs"] | undefined;
  readonly conversationId: string;
  readonly depth?: number | undefined;
  readonly visitedConversationIds?: ReadonlySet<string> | undefined;
  readonly stopSignal: { stopped: boolean };
}): Effect.Effect<void> {
  return Effect.gen(function* () {
    const depth = input.depth ?? 1;
    if (depth > MAX_SUBAGENT_NESTING_DEPTH) {
      return;
    }
    const convId = input.conversationId.trim();
    const visited = new Set(input.visitedConversationIds ?? []);
    if (!convId || visited.has(convId)) {
      return;
    }
    visited.add(convId);

    const { callbacks } = input;
    const pollIntervalMs = callbacks.pollIntervalMs ?? DEFAULT_POLL_INTERVAL_MS;
    const ownProviderRefs: NonNullable<ProviderRuntimeEvent["providerRefs"]> = {
      providerThreadId: input.subagentId,
      providerParentThreadId: callbacks.rootProviderParentId,
    };

    let processedLineCount = 0;
    let activeTurnIndex = 0;
    let currentChildTurnId: TurnId | undefined;
    let totalProcessedTokens = 0;
    const pendingTools: PendingChildToolCall[] = [];
    const activeNestedPollers = new Map<
      string,
      { readonly stopSignal: { stopped: boolean }; settled: boolean }
    >();

    const ensureChildTurnStarted = () =>
      Effect.gen(function* () {
        if (currentChildTurnId !== undefined) {
          return currentChildTurnId;
        }
        activeTurnIndex += 1;
        const nextTurnId = TurnId.makeUnsafe(`${input.subagentId}:turn:${activeTurnIndex}`);
        currentChildTurnId = nextTurnId;
        const stamp = yield* callbacks.makeEventStamp();
        yield* callbacks.emitEvent({
          type: "turn.started",
          ...stamp,
          provider: PROVIDER,
          threadId: callbacks.threadId,
          turnId: nextTurnId,
          providerRefs: ownProviderRefs,
          payload: {},
        });
        return nextTurnId;
      });

    const completeChildTurnIfOpen = (state: "completed" | "failed" | "interrupted") =>
      Effect.gen(function* () {
        if (currentChildTurnId === undefined) {
          return;
        }
        const finishingTurnId = currentChildTurnId;
        currentChildTurnId = undefined;
        const stamp = yield* callbacks.makeEventStamp();
        yield* callbacks.emitEvent({
          type: "turn.completed",
          ...stamp,
          provider: PROVIDER,
          threadId: callbacks.threadId,
          turnId: finishingTurnId,
          providerRefs: ownProviderRefs,
          payload: { state },
        });
      });

    let idleCandidateDetected = false;
    let idlePollsAfterCandidate = 0;

    while (!input.stopSignal.stopped) {
      const paths = yield* Effect.promise(() =>
        resolveAntigravityTranscriptPaths({
          conversationId: convId,
          homeDir: callbacks.homeDir,
          geminiConfigDir: callbacks.geminiConfigDir,
        }),
      );
      const lines = paths
        ? yield* Effect.promise(() => readCompleteJsonlLines(paths.compactPath))
        : [];

      let sawNewStepInPass = false;

      while (processedLineCount < lines.length && !input.stopSignal.stopped) {
        const lineIndex = processedLineCount;
        const rawLine = lines[lineIndex]!;
        let parsed: unknown;
        try {
          parsed = JSON.parse(rawLine);
        } catch {
          // Half-flushed JSON line; retry on next tick.
          break;
        }
        if (!isRecord(parsed)) {
          processedLineCount += 1;
          continue;
        }
        const status = trimNonEmpty(parsed.status);
        if (status && status !== "DONE" && status !== "ERROR" && status !== "FAILED") {
          // Step is still in-flight in `agy`; wait until `agy` marks the step settled.
          break;
        }

        let stepRecord: Record<string, unknown> = parsed;
        const truncatedFields = Array.isArray(parsed.truncated_fields)
          ? parsed.truncated_fields
          : [];
        if (paths && truncatedFields.includes("content")) {
          const fullRecord = yield* Effect.promise(() =>
            readFullTranscriptLineAt(paths.fullPath, lineIndex),
          );
          if (fullRecord) {
            stepRecord = fullRecord;
          }
        }

        processedLineCount += 1;
        sawNewStepInPass = true;
        idleCandidateDetected = false;
        idlePollsAfterCandidate = 0;

        const stepType = trimNonEmpty(stepRecord.type);
        const stepIndex =
          typeof stepRecord.step_index === "number" ? stepRecord.step_index : lineIndex;

        if (stepType === "USER_INPUT") {
          const rawContent = typeof stepRecord.content === "string" ? stepRecord.content : "";
          const brief = unwrapAntigravityTranscriptUserBrief(rawContent);
          const turnId = yield* ensureChildTurnStarted();
          if (brief) {
            const stamp = yield* callbacks.makeEventStamp();
            yield* callbacks.emitEvent({
              type: "item.completed",
              ...stamp,
              provider: PROVIDER,
              threadId: callbacks.threadId,
              turnId,
              itemId: RuntimeItemId.makeUnsafe(`${input.subagentId}:brief:${stepIndex}`),
              providerRefs: ownProviderRefs,
              payload: {
                itemType: "user_message",
                status: "completed",
                detail: brief,
              },
            });
          }
          continue;
        }

        if (stepType === "PLANNER_RESPONSE") {
          const turnId = yield* ensureChildTurnStarted();
          const modelSlug = trimNonEmpty(stepRecord.model) ?? "gemini-4-carbon";
          const inputTokens =
            typeof stepRecord.input_tokens === "number" ? stepRecord.input_tokens : 0;
          const cacheReadTokens =
            typeof stepRecord.cache_read_tokens === "number" ? stepRecord.cache_read_tokens : 0;
          const outputTokens =
            typeof stepRecord.output_tokens === "number" ? stepRecord.output_tokens : 0;
          const totalPromptTokens = inputTokens + cacheReadTokens + outputTokens;

          if (totalPromptTokens > 0) {
            const usageSnapshot = buildAntigravityPromptUsageSnapshot({
              usage: {
                inputTokens,
                cachedReadTokens: cacheReadTokens,
                outputTokens,
                totalTokens: totalPromptTokens,
              },
              model: modelSlug,
              previousTotalProcessedTokens: totalProcessedTokens,
              currentContextUsedTokens: totalPromptTokens,
            });
            if (usageSnapshot) {
              totalProcessedTokens = usageSnapshot.nextTotalProcessedTokens;
              yield* callbacks.emitEvent(
                makeAcpTokenUsageEvent({
                  stamp: yield* callbacks.makeEventStamp(),
                  provider: PROVIDER,
                  threadId: callbacks.threadId,
                  turnId,
                  providerRefs: ownProviderRefs,
                  usage: usageSnapshot.snapshot,
                  rawPayload: {},
                }),
              );
            }
          }

          const thinkingText = trimNonEmpty(stepRecord.thinking);
          if (thinkingText) {
            const reasoningItemId = `${input.subagentId}:reasoning:${stepIndex}`;
            const startStamp = yield* callbacks.makeEventStamp();
            yield* callbacks.emitEvent({
              type: "item.started",
              ...startStamp,
              provider: PROVIDER,
              threadId: callbacks.threadId,
              turnId,
              itemId: RuntimeItemId.makeUnsafe(reasoningItemId),
              providerRefs: ownProviderRefs,
              payload: {
                itemType: "reasoning",
                status: "inProgress",
              },
            });
            yield* callbacks.emitEvent(
              makeAcpContentDeltaEvent({
                stamp: yield* callbacks.makeEventStamp(),
                provider: PROVIDER,
                threadId: callbacks.threadId,
                turnId,
                itemId: reasoningItemId,
                text: thinkingText,
                streamKind: "reasoning_text",
                providerRefs: ownProviderRefs,
                rawPayload: {},
              }),
            );
            const endStamp = yield* callbacks.makeEventStamp();
            yield* callbacks.emitEvent({
              type: "item.completed",
              ...endStamp,
              provider: PROVIDER,
              threadId: callbacks.threadId,
              turnId,
              itemId: RuntimeItemId.makeUnsafe(reasoningItemId),
              providerRefs: ownProviderRefs,
              payload: {
                itemType: "reasoning",
                status: "completed",
                detail: thinkingText,
              },
            });
          }

          const rawToolCalls = Array.isArray(stepRecord.tool_calls) ? stepRecord.tool_calls : [];
          for (let toolIndex = 0; toolIndex < rawToolCalls.length; toolIndex += 1) {
            const rawTool = rawToolCalls[toolIndex];
            if (!isRecord(rawTool)) continue;
            const toolName = trimNonEmpty(rawTool.name) ?? "tool";
            const decodedArgs = decodeTranscriptToolArgs(rawTool.args);
            const itemId = `${input.subagentId}:tool:${stepIndex}:${toolIndex}`;

            if (toolName === "invoke_subagent") {
              const nestedSubagentId = `${input.subagentId}:nested:${stepIndex}:${toolIndex}`;
              const baseToolCall: AcpToolCallState = {
                toolCallId: itemId,
                kind: ACP_SUBAGENT_TOOL_KIND,
                title: trimNonEmpty(decodedArgs.Role) ?? "Subagent task",
                status: "pending",
                data: {
                  toolCallId: itemId,
                  rawInput: decodedArgs,
                },
              };
              const enriched = enrichAntigravitySubagentToolCall({
                toolCall: baseToolCall,
                subagentId: nestedSubagentId,
                isBackground: true,
              });
              yield* callbacks.emitEvent(
                makeAcpToolCallEvent({
                  stamp: yield* callbacks.makeEventStamp(),
                  provider: PROVIDER,
                  threadId: callbacks.threadId,
                  turnId,
                  toolCall: enriched,
                  providerRefs: ownProviderRefs,
                  rawPayload: rawTool,
                }),
              );
              const taskStamp = yield* callbacks.makeEventStamp();
              const nestedDesc = trimNonEmpty(decodedArgs.Role) ?? trimNonEmpty(decodedArgs.Prompt);
              const nestedRole = trimNonEmpty(decodedArgs.TypeName);
              yield* callbacks.emitEvent({
                type: "task.started",
                ...taskStamp,
                provider: PROVIDER,
                threadId: callbacks.threadId,
                turnId,
                providerRefs: ownProviderRefs,
                payload: {
                  taskId: RuntimeTaskId.makeUnsafe(nestedSubagentId),
                  toolUseId: nestedSubagentId,
                  taskType: "subagent",
                  ...(nestedRole ? { subagentType: nestedRole } : {}),
                  ...(nestedDesc ? { description: nestedDesc } : {}),
                },
              });
              pendingTools.push({
                toolName,
                itemId,
                args: decodedArgs,
                nestedSubagentId,
              });
            } else {
              const classified = classifyTranscriptToolKind(toolName);
              const detail = summarizeTranscriptToolDetail(toolName, decodedArgs);
              const toolState: AcpToolCallState = {
                toolCallId: itemId,
                kind: classified.kind,
                title: trimNonEmpty(decodedArgs.toolSummary) ?? classified.title,
                status: "pending",
                ...(detail ? { detail } : {}),
                data: {
                  toolCallId: itemId,
                  kind: classified.kind,
                  rawInput: decodedArgs,
                },
              };
              yield* callbacks.emitEvent(
                makeAcpToolCallEvent({
                  stamp: yield* callbacks.makeEventStamp(),
                  provider: PROVIDER,
                  threadId: callbacks.threadId,
                  turnId,
                  toolCall: toolState,
                  providerRefs: ownProviderRefs,
                  rawPayload: rawTool,
                }),
              );
              pendingTools.push({ toolName, itemId, args: decodedArgs });
            }
          }

          const assistantContent = trimNonEmpty(stepRecord.content);
          if (assistantContent) {
            const msgItemId = `${input.subagentId}:msg:${stepIndex}`;
            yield* callbacks.emitEvent(
              makeAcpAssistantItemEvent({
                stamp: yield* callbacks.makeEventStamp(),
                provider: PROVIDER,
                threadId: callbacks.threadId,
                turnId,
                itemId: msgItemId,
                lifecycle: "item.started",
                providerRefs: ownProviderRefs,
              }),
            );
            yield* callbacks.emitEvent(
              makeAcpContentDeltaEvent({
                stamp: yield* callbacks.makeEventStamp(),
                provider: PROVIDER,
                threadId: callbacks.threadId,
                turnId,
                itemId: msgItemId,
                text: assistantContent,
                streamKind: "assistant_text",
                providerRefs: ownProviderRefs,
                rawPayload: {},
              }),
            );
            yield* callbacks.emitEvent(
              makeAcpAssistantItemEvent({
                stamp: yield* callbacks.makeEventStamp(),
                provider: PROVIDER,
                threadId: callbacks.threadId,
                turnId,
                itemId: msgItemId,
                lifecycle: "item.completed",
                providerRefs: ownProviderRefs,
              }),
            );
          }

          if (rawToolCalls.length === 0) {
            idleCandidateDetected = true;
          }
          continue;
        }

        if (stepType === "GENERIC") {
          const pending = pendingTools.shift();
          if (!pending) {
            continue;
          }
          const turnId = yield* ensureChildTurnStarted();
          const rawContent = typeof stepRecord.content === "string" ? stepRecord.content : "";
          const cleanedOutput = stripGenericTimestampHeader(rawContent);

          if (pending.toolName === "invoke_subagent" && pending.nestedSubagentId) {
            const nestedSubagentId = pending.nestedSubagentId;
            const nestedConvId = extractConversationIdFromText(cleanedOutput);
            const completedBase: AcpToolCallState = {
              toolCallId: pending.itemId,
              kind: ACP_SUBAGENT_TOOL_KIND,
              title: trimNonEmpty(pending.args.Role) ?? "Subagent task",
              status: "completed",
              data: {
                toolCallId: pending.itemId,
                rawInput: pending.args,
                rawOutput: cleanedOutput,
              },
            };
            const enriched = enrichAntigravitySubagentToolCall({
              toolCall: completedBase,
              subagentId: nestedSubagentId,
              isBackground: nestedConvId !== undefined,
              conversationId: nestedConvId,
            });
            yield* callbacks.emitEvent(
              makeAcpToolCallEvent({
                stamp: yield* callbacks.makeEventStamp(),
                provider: PROVIDER,
                threadId: callbacks.threadId,
                turnId,
                toolCall: enriched,
                providerRefs: ownProviderRefs,
                rawPayload: {},
              }),
            );

            if (nestedConvId && !visited.has(nestedConvId)) {
              const nestedStopSignal = { stopped: false };
              const nestedTracker = { stopSignal: nestedStopSignal, settled: false };
              activeNestedPollers.set(nestedSubagentId, nestedTracker);
              const nestedTurnId = turnId;
              yield* pollAntigravitySubagentTranscript({
                callbacks: {
                  ...callbacks,
                  onRootSubagentSettled: (settledNestedId, nestedStatus) =>
                    Effect.gen(function* () {
                      nestedTracker.settled = true;
                      const doneStamp = yield* callbacks.makeEventStamp();
                      yield* callbacks.emitEvent({
                        type: "task.completed",
                        ...doneStamp,
                        provider: PROVIDER,
                        threadId: callbacks.threadId,
                        turnId: nestedTurnId,
                        providerRefs: ownProviderRefs,
                        payload: {
                          taskId: RuntimeTaskId.makeUnsafe(settledNestedId),
                          toolUseId: settledNestedId,
                          status: nestedStatus,
                        },
                      });
                    }),
                },
                subagentId: nestedSubagentId,
                launcherProviderRefs: ownProviderRefs,
                conversationId: nestedConvId,
                depth: depth + 1,
                visitedConversationIds: visited,
                stopSignal: nestedStopSignal,
              }).pipe(Effect.forkDetach, Effect.asVoid);
            } else {
              const doneStamp = yield* callbacks.makeEventStamp();
              yield* callbacks.emitEvent({
                type: "task.completed",
                ...doneStamp,
                provider: PROVIDER,
                threadId: callbacks.threadId,
                turnId,
                providerRefs: ownProviderRefs,
                payload: {
                  taskId: RuntimeTaskId.makeUnsafe(nestedSubagentId),
                  toolUseId: nestedSubagentId,
                  status: "completed",
                },
              });
            }
          } else {
            const classified = classifyTranscriptToolKind(pending.toolName);
            const detail = summarizeTranscriptToolDetail(pending.toolName, pending.args);
            const completedTool: AcpToolCallState = {
              toolCallId: pending.itemId,
              kind: classified.kind,
              title: trimNonEmpty(pending.args.toolSummary) ?? classified.title,
              status: "completed",
              ...(detail ? { detail } : {}),
              data: {
                toolCallId: pending.itemId,
                kind: classified.kind,
                rawInput: pending.args,
                rawOutput: cleanedOutput,
              },
            };
            yield* callbacks.emitEvent(
              makeAcpToolCallEvent({
                stamp: yield* callbacks.makeEventStamp(),
                provider: PROVIDER,
                threadId: callbacks.threadId,
                turnId,
                toolCall: completedTool,
                providerRefs: ownProviderRefs,
                rawPayload: {},
              }),
            );
          }
        }
      }

      const anyNestedLive = Array.from(activeNestedPollers.values()).some(
        (entry) => !entry.settled && !entry.stopSignal.stopped,
      );
      if (idleCandidateDetected && pendingTools.length === 0 && !anyNestedLive) {
        if (!sawNewStepInPass) {
          idlePollsAfterCandidate += 1;
        }
        // Confirm one quiet poll after the terminal assistant response so fast
        // back-to-back steps are not cut off mid-flush.
        if (idlePollsAfterCandidate >= 1) {
          yield* completeChildTurnIfOpen("completed");
          if (callbacks.onRootSubagentSettled) {
            yield* callbacks.onRootSubagentSettled(input.subagentId, "completed");
          }
          break;
        }
      }

      yield* Effect.promise(
        () =>
          new Promise<void>((resolve) => {
            const timer = setTimeout(resolve, pollIntervalMs);
            timer.unref?.();
          }),
      );
    }

    for (const nested of activeNestedPollers.values()) {
      nested.stopSignal.stopped = true;
    }
    if (input.stopSignal.stopped) {
      yield* completeChildTurnIfOpen("interrupted");
    }
  });
}
