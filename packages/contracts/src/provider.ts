import { Schema } from "effect";
import { TrimmedNonEmptyString } from "./baseSchemas";
import {
  ApprovalRequestId,
  EventId,
  IsoDateTime,
  NonNegativeInt,
  PositiveInt,
  ProviderItemId,
  RuntimeTaskId,
  ThreadId,
  TurnId,
} from "./baseSchemas";
import {
  ChatAttachment,
  ModelSelection,
  PROVIDER_SEND_TURN_MAX_ATTACHMENTS,
  PROVIDER_SEND_TURN_MAX_INPUT_CHARS,
  ProviderApprovalDecision,
  ProviderApprovalPolicy,
  ProviderInteractionMode,
  ProviderKind,
  ProviderRequestKind,
  ProviderReviewTarget,
  ProviderSandboxMode,
  ProviderStartOptions,
  ProviderUserInputAnswers,
  RuntimeMode,
} from "./orchestration";
import { ProviderDriverKind, ProviderInstanceId } from "./providerInstance";
import { ProviderMentionReference, ProviderSkillReference } from "./providerDiscovery";
import { ContextUsageCategory } from "./providerRuntime";

const ProviderSessionStatus = Schema.Literals([
  "connecting",
  "ready",
  "running",
  "error",
  "closed",
]);

export const ProviderSession = Schema.Struct({
  provider: ProviderDriverKind,
  providerInstanceId: Schema.optional(ProviderInstanceId),
  status: ProviderSessionStatus,
  runtimeMode: RuntimeMode,
  cwd: Schema.optional(TrimmedNonEmptyString),
  model: Schema.optional(TrimmedNonEmptyString),
  threadId: ThreadId,
  resumeCursor: Schema.optional(Schema.Unknown),
  activeTurnId: Schema.optional(TurnId),
  /** Launch preference, even when the native CLI defers to its own configuration. */
  backgroundCompactionEnabled: Schema.optional(Schema.Boolean),
  createdAt: IsoDateTime,
  updatedAt: IsoDateTime,
  lastError: Schema.optional(TrimmedNonEmptyString),
});
export type ProviderSession = typeof ProviderSession.Type;

export const ProviderTaskReconciliation = Schema.Struct({
  interactionMode: Schema.optional(ProviderInteractionMode),
  taskId: RuntimeTaskId,
  turnId: Schema.optional(TurnId),
  toolUseId: Schema.optional(TrimmedNonEmptyString),
  parentAgentId: Schema.optional(TrimmedNonEmptyString),
});
export type ProviderTaskReconciliation = typeof ProviderTaskReconciliation.Type;

export const ProviderSessionStartInput = Schema.Struct({
  threadId: ThreadId,
  provider: Schema.optional(ProviderDriverKind),
  lifecycleGeneration: Schema.optional(TrimmedNonEmptyString),
  providerInstanceId: Schema.optional(ProviderInstanceId),
  cwd: Schema.optional(TrimmedNonEmptyString),
  /**
   * Extra folders of a multi-folder project the session may read and write besides `cwd`.
   * Only providers that can grant them natively (Codex, Claude, Antigravity) receive this.
   */
  additionalDirectories: Schema.optional(Schema.Array(TrimmedNonEmptyString)),
  modelSelection: Schema.optional(ModelSelection),
  resumeCursor: Schema.optional(Schema.Unknown),
  /** Devin tasks Saint previously stopped and must reconcile against resume replay. */
  pendingTaskReconciliations: Schema.optional(Schema.Array(ProviderTaskReconciliation)),
  forkSourceResumeCursor: Schema.optional(Schema.Unknown),
  approvalPolicy: Schema.optional(ProviderApprovalPolicy),
  sandboxMode: Schema.optional(ProviderSandboxMode),
  providerOptions: Schema.optional(ProviderStartOptions),
  /** Explicit per-thread provisioning for the Linux computer MCP tools. */
  enableComputerControl: Schema.optional(Schema.Boolean),
  /**
   * Pre-approve the Saint group/gateway MCP tools (`mcp__saint__*`,
   * `saint_*`) for this session even when the runtime mode would normally ask
   * for approval. The gateway already authorizes them server-side; the
   * interactive prompt only adds friction for trusted principals such as a
   * group coordinator. File edits and shell commands still ask.
   */
  autoApproveSaintTools: Schema.optional(Schema.Boolean),
  runtimeMode: RuntimeMode,
});
export type ProviderSessionStartInput = typeof ProviderSessionStartInput.Type;

export const ProviderSendTurnInput = Schema.Struct({
  threadId: ThreadId,
  input: Schema.optional(
    TrimmedNonEmptyString.check(Schema.isMaxLength(PROVIDER_SEND_TURN_MAX_INPUT_CHARS)),
  ),
  attachments: Schema.optional(
    Schema.Array(ChatAttachment).check(Schema.isMaxLength(PROVIDER_SEND_TURN_MAX_ATTACHMENTS)),
  ),
  skills: Schema.optional(Schema.Array(ProviderSkillReference)),
  mentions: Schema.optional(Schema.Array(ProviderMentionReference)),
  modelSelection: Schema.optional(ModelSelection),
  interactionMode: Schema.optional(ProviderInteractionMode),
});
export type ProviderSendTurnInput = typeof ProviderSendTurnInput.Type;
export const ProviderSteerTurnInput = ProviderSendTurnInput;
export type ProviderSteerTurnInput = typeof ProviderSteerTurnInput.Type;

export const ProviderForkThreadInput = Schema.Struct({
  sourceThreadId: ThreadId,
  threadId: ThreadId,
  lifecycleGeneration: Schema.optional(TrimmedNonEmptyString),
  /** External imports must pin a completed native transcript boundary. */
  requireCompletedSource: Schema.optional(Schema.Boolean),
  /**
   * Fork only the native history through the end of this source turn ("Fork
   * from this turn"). Absent = the source's latest point. An adapter that
   * cannot honor the boundary must not fork at the latest point instead; the
   * caller then rebuilds the fork from its imported transcript.
   */
  throughTurnId: Schema.optional(TurnId),
  providerInstanceId: Schema.optional(ProviderInstanceId),
  sourceResumeCursor: Schema.optional(Schema.Unknown),
  sourceCwd: Schema.optional(TrimmedNonEmptyString),
  cwd: Schema.optional(TrimmedNonEmptyString),
  /** Extra folders of a multi-folder project; see `ProviderSessionStartInput`. */
  additionalDirectories: Schema.optional(Schema.Array(TrimmedNonEmptyString)),
  modelSelection: Schema.optional(ModelSelection),
  providerOptions: Schema.optional(ProviderStartOptions),
  /**
   * The computer-control fact a start would carry, so a fork leases the same
   * gateway capabilities as its source instead of silently losing
   * `computer:control` at the fork boundary.
   */
  enableComputerControl: Schema.optional(Schema.Boolean),
  /**
   * Same hand-off as `enableComputerControl`: the gateway-approval fact a
   * start would carry, so a fork leases the same pre-approved Saint tools as
   * its source session.
   */
  autoApproveSaintTools: Schema.optional(Schema.Boolean),
  runtimeMode: RuntimeMode,
});
export type ProviderForkThreadInput = typeof ProviderForkThreadInput.Type;

export const ProviderForkThreadResult = Schema.Struct({
  threadId: ThreadId,
  resumeCursor: Schema.optional(Schema.Unknown),
});
export type ProviderForkThreadResult = typeof ProviderForkThreadResult.Type;

export const ProviderTurnStartResult = Schema.Struct({
  threadId: ThreadId,
  turnId: TurnId,
  resumeCursor: Schema.optional(Schema.Unknown),
});
export type ProviderTurnStartResult = typeof ProviderTurnStartResult.Type;

export const ProviderStartReviewInput = Schema.Struct({
  threadId: ThreadId,
  target: ProviderReviewTarget,
});
export type ProviderStartReviewInput = typeof ProviderStartReviewInput.Type;

export const ProviderInterruptTurnInput = Schema.Struct({
  threadId: ThreadId,
  turnId: Schema.optional(TurnId),
  providerThreadId: Schema.optional(TrimmedNonEmptyString),
});
export type ProviderInterruptTurnInput = typeof ProviderInterruptTurnInput.Type;

export const ProviderStopTaskInput = Schema.Struct({
  threadId: ThreadId,
  taskId: TrimmedNonEmptyString,
});
export type ProviderStopTaskInput = typeof ProviderStopTaskInput.Type;

export const ProviderBackgroundTaskInput = Schema.Struct({
  threadId: ThreadId,
  toolUseId: TrimmedNonEmptyString,
});
export type ProviderBackgroundTaskInput = typeof ProviderBackgroundTaskInput.Type;

export const ProviderSteerSubagentInput = Schema.Struct({
  threadId: ThreadId,
  providerThreadId: TrimmedNonEmptyString,
  input: Schema.optional(
    TrimmedNonEmptyString.check(Schema.isMaxLength(PROVIDER_SEND_TURN_MAX_INPUT_CHARS)),
  ),
  attachments: Schema.optional(
    Schema.Array(ChatAttachment).check(Schema.isMaxLength(PROVIDER_SEND_TURN_MAX_ATTACHMENTS)),
  ),
  skills: Schema.optional(Schema.Array(ProviderSkillReference)),
  mentions: Schema.optional(Schema.Array(ProviderMentionReference)),
});
export type ProviderSteerSubagentInput = typeof ProviderSteerSubagentInput.Type;

export const ProviderStopSessionInput = Schema.Struct({
  threadId: ThreadId,
});
export type ProviderStopSessionInput = typeof ProviderStopSessionInput.Type;

export const ProviderCompactThreadInput = Schema.Struct({
  threadId: ThreadId,
});
export type ProviderCompactThreadInput = typeof ProviderCompactThreadInput.Type;

export const ProviderGetContextUsageInput = Schema.Struct({
  threadId: ThreadId,
});
export type ProviderGetContextUsageInput = typeof ProviderGetContextUsageInput.Type;

export const ProviderContextUsageMcpTool = Schema.Struct({
  name: Schema.String,
  serverName: Schema.String,
  tokens: NonNegativeInt,
  isLoaded: Schema.optional(Schema.Boolean),
});
export type ProviderContextUsageMcpTool = typeof ProviderContextUsageMcpTool.Type;

export const ProviderContextUsageDeferredTool = Schema.Struct({
  name: Schema.String,
  tokens: NonNegativeInt,
  isLoaded: Schema.Boolean,
});
export type ProviderContextUsageDeferredTool = typeof ProviderContextUsageDeferredTool.Type;

export const ProviderContextUsageNamedTokens = Schema.Struct({
  name: Schema.String,
  tokens: NonNegativeInt,
});
export type ProviderContextUsageNamedTokens = typeof ProviderContextUsageNamedTokens.Type;

export const ProviderContextUsageMemoryFile = Schema.Struct({
  path: Schema.String,
  type: Schema.String,
  tokens: NonNegativeInt,
});
export type ProviderContextUsageMemoryFile = typeof ProviderContextUsageMemoryFile.Type;

export const ProviderContextUsageAgent = Schema.Struct({
  agentType: Schema.String,
  source: Schema.String,
  tokens: NonNegativeInt,
});
export type ProviderContextUsageAgent = typeof ProviderContextUsageAgent.Type;

export const ProviderContextUsageSkills = Schema.Struct({
  totalSkills: NonNegativeInt,
  includedSkills: NonNegativeInt,
  tokens: NonNegativeInt,
  skillFrontmatter: Schema.Array(
    Schema.Struct({
      name: Schema.String,
      source: Schema.String,
      tokens: NonNegativeInt,
    }),
  ),
});
export type ProviderContextUsageSkills = typeof ProviderContextUsageSkills.Type;

export const ProviderContextUsageMessageBreakdown = Schema.Struct({
  toolCallTokens: NonNegativeInt,
  toolResultTokens: NonNegativeInt,
  attachmentTokens: NonNegativeInt,
  assistantMessageTokens: NonNegativeInt,
  userMessageTokens: NonNegativeInt,
  redirectedContextTokens: NonNegativeInt,
  unattributedTokens: NonNegativeInt,
  toolCallsByType: Schema.Array(
    Schema.Struct({
      name: Schema.String,
      callTokens: NonNegativeInt,
      resultTokens: NonNegativeInt,
    }),
  ),
  attachmentsByType: Schema.Array(
    Schema.Struct({
      name: Schema.String,
      tokens: NonNegativeInt,
    }),
  ),
});
export type ProviderContextUsageMessageBreakdown = typeof ProviderContextUsageMessageBreakdown.Type;

export const ProviderGetContextUsageResult = Schema.Struct({
  supported: Schema.Boolean,
  live: Schema.Boolean,
  provider: Schema.optional(ProviderKind),
  model: Schema.optional(Schema.String),
  totalTokens: Schema.optional(NonNegativeInt),
  maxTokens: Schema.optional(PositiveInt),
  rawMaxTokens: Schema.optional(PositiveInt),
  autoCompactThreshold: Schema.optional(PositiveInt),
  percentage: Schema.optional(Schema.Finite),
  isAutoCompactEnabled: Schema.optional(Schema.Boolean),
  categories: Schema.Array(ContextUsageCategory),
  mcpTools: Schema.Array(ProviderContextUsageMcpTool),
  deferredBuiltinTools: Schema.Array(ProviderContextUsageDeferredTool),
  systemTools: Schema.Array(ProviderContextUsageNamedTokens),
  systemPromptSections: Schema.Array(ProviderContextUsageNamedTokens),
  memoryFiles: Schema.Array(ProviderContextUsageMemoryFile),
  agents: Schema.Array(ProviderContextUsageAgent),
  skills: Schema.optional(ProviderContextUsageSkills),
  messageBreakdown: Schema.optional(ProviderContextUsageMessageBreakdown),
});
export type ProviderGetContextUsageResult = typeof ProviderGetContextUsageResult.Type;

export const ProviderGetMcpStatusInput = Schema.Struct({
  threadId: ThreadId,
});
export type ProviderGetMcpStatusInput = typeof ProviderGetMcpStatusInput.Type;

/**
 * Live states come from providers that report MCP connection status
 * (Claude). `configured` means the server was passed to the provider but the
 * provider does not report a live connection state for it.
 */
export const ProviderMcpServerState = Schema.Literals([
  "connected",
  "needs-auth",
  "failed",
  "pending",
  "disabled",
  "configured",
]);
export type ProviderMcpServerState = typeof ProviderMcpServerState.Type;

export const ProviderMcpServerStatus = Schema.Struct({
  name: TrimmedNonEmptyString,
  status: ProviderMcpServerState,
  toolCount: Schema.optional(NonNegativeInt),
  scope: Schema.optional(Schema.String),
  /** Server config type, e.g. `stdio`, `http`, `sse`, `sdk`, `claudeai-proxy`. */
  transport: Schema.optional(Schema.String),
  error: Schema.optional(Schema.String),
});
export type ProviderMcpServerStatus = typeof ProviderMcpServerStatus.Type;

export const ProviderGetMcpStatusResult = Schema.Struct({
  supported: Schema.Boolean,
  live: Schema.Boolean,
  servers: Schema.Array(ProviderMcpServerStatus),
});
export type ProviderGetMcpStatusResult = typeof ProviderGetMcpStatusResult.Type;

export const ProviderRespondToRequestInput = Schema.Struct({
  threadId: ThreadId,
  requestId: ApprovalRequestId,
  lifecycleGeneration: Schema.optional(TrimmedNonEmptyString),
  decision: ProviderApprovalDecision,
});
export type ProviderRespondToRequestInput = typeof ProviderRespondToRequestInput.Type;

export const ProviderRespondToUserInputInput = Schema.Struct({
  threadId: ThreadId,
  requestId: ApprovalRequestId,
  lifecycleGeneration: Schema.optional(TrimmedNonEmptyString),
  answers: ProviderUserInputAnswers,
});
export type ProviderRespondToUserInputInput = typeof ProviderRespondToUserInputInput.Type;

const ProviderEventKind = Schema.Literals(["session", "notification", "request", "error"]);

export const ProviderEvent = Schema.Struct({
  id: EventId,
  kind: ProviderEventKind,
  provider: ProviderDriverKind,
  providerInstanceId: Schema.optional(ProviderInstanceId),
  threadId: ThreadId,
  createdAt: IsoDateTime,
  method: TrimmedNonEmptyString,
  message: Schema.optional(TrimmedNonEmptyString),
  turnId: Schema.optional(TurnId),
  parentTurnId: Schema.optional(TurnId),
  itemId: Schema.optional(ProviderItemId),
  requestId: Schema.optional(ApprovalRequestId),
  requestKind: Schema.optional(ProviderRequestKind),
  lifecycleGeneration: Schema.optional(TrimmedNonEmptyString),
  providerThreadId: Schema.optional(TrimmedNonEmptyString),
  providerParentThreadId: Schema.optional(TrimmedNonEmptyString),
  textDelta: Schema.optional(Schema.String),
  payload: Schema.optional(Schema.Unknown),
});
export type ProviderEvent = typeof ProviderEvent.Type;
