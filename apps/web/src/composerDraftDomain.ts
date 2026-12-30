import { localThreadId, unscopeThread, type ScopedThreadId } from "@saint/shared/hostId";
import type { PendingUserInputRecoveryDraft } from "./pendingUserInputRecovery";
import type { ComposerComputerControlMode } from "./computerControlMode";
// FILE: composerDraftDomain.ts
// Purpose: Defines composer draft state, stable defaults, and content/project normalization.
// Exports: Internal domain primitives plus public facade types.

import {
  type MessageId,
  type ModelSelection,
  type OrchestrationLatestTurn,
  type OrchestrationThreadPullRequest,
  type ProjectId,
  type ProviderInteractionMode,
  type ProviderInstanceId,
  type ProviderKind,
  type ProviderMentionReference,
  type ProviderModelOptions,
  type ProviderSkillReference,
  type ProviderStartOptions,
  type RuntimeMode,
  type ThreadId,
} from "@saint/contracts";
import * as Equal from "effect/Equal";
import * as Schema from "effect/Schema";
import { shallow } from "zustand/vanilla/shallow";

import { normalizeAssistantSelectionAttachment } from "./lib/assistantSelections";
import { type BrowserAnnotationDraft, normalizeBrowserAnnotations } from "./lib/browserAnnotations";
import type { ComposerImageSource } from "./lib/composerImageSource";
import {
  type PastedTextDraft,
  countPastedTextLines,
  createPastedTextDraft,
  normalizePastedTextContent,
} from "./lib/composerPastedText";
import {
  type FileCommentDraft,
  type FileCommentSelection,
  normalizeFileCommentSelection,
} from "./lib/fileComments";
import {
  type PullRequestContextDraft,
  normalizePullRequestContexts,
} from "./lib/pullRequestContext";
import {
  INLINE_TERMINAL_CONTEXT_PLACEHOLDER,
  type TerminalContextDraft,
  ensureInlineTerminalContextPlaceholders,
  normalizeTerminalContextText,
} from "./lib/terminalContext";
import {
  type ChatAssistantSelectionAttachment,
  type ChatFileAttachment,
  type ChatImageAttachment,
  DEFAULT_INTERACTION_MODE,
  DEFAULT_RUNTIME_MODE,
  type ThreadPrimarySurface,
} from "./types";

export const COMPOSER_DRAFT_STORAGE_KEY = "saint:composer-drafts:v2";
// v1 keyed drafts by bare thread id. Read once as this computer's threads, then left alone for a rollback.
export const LEGACY_COMPOSER_DRAFT_STORAGE_KEY = "saint:composer-drafts:v1";
export const COMPOSER_DRAFT_STORAGE_VERSION = 6;
export type DraftThreadEnvMode = "local" | "worktree";
const TERMINAL_DRAFT_THREAD_MAPPING_SUFFIX = "::terminal";

const PersistedComposerAppSnapSource = Schema.Struct({
  kind: Schema.Literal("appsnap"),
  captureId: Schema.String,
  capturedAt: Schema.String,
  appName: Schema.NullOr(Schema.String),
  bundleIdentifier: Schema.optionalKey(Schema.NullOr(Schema.String)),
  appIconDataUrl: Schema.optionalKey(Schema.NullOr(Schema.String)),
  windowTitle: Schema.NullOr(Schema.String),
});

const LegacyPersistedComposerAppSnapSource = Schema.Struct({
  kind: Schema.Literal("appshot"),
  captureId: Schema.String,
  capturedAt: Schema.String,
  appName: Schema.NullOr(Schema.String),
  bundleIdentifier: Schema.optionalKey(Schema.NullOr(Schema.String)),
  appIconDataUrl: Schema.optionalKey(Schema.NullOr(Schema.String)),
  windowTitle: Schema.NullOr(Schema.String),
});

export const PersistedComposerImageAttachment = Schema.Struct({
  id: Schema.String,
  name: Schema.String,
  mimeType: Schema.String,
  sizeBytes: Schema.Number,
  dataUrl: Schema.optionalKey(Schema.String),
  blobKey: Schema.optionalKey(Schema.String),
  source: Schema.optionalKey(
    Schema.Union([PersistedComposerAppSnapSource, LegacyPersistedComposerAppSnapSource]),
  ),
});

export type PersistedComposerImageAttachment = typeof PersistedComposerImageAttachment.Type;

export type ComposerAttachmentPersistenceResult = "persisted" | "rejected" | "unverified";

export interface ComposerImageAttachment extends Omit<ChatImageAttachment, "previewUrl"> {
  previewUrl: string;
  file: File;
  source?: ComposerImageSource | undefined;
}

export interface ComposerFileAttachment extends ChatFileAttachment {
  file: File;
}

export interface ComposerPromptHistorySavedDraft {
  prompt: string;
  images: ComposerImageAttachment[];
  files: ComposerFileAttachment[];
  nonPersistedImageIds: string[];
  persistedAttachments: PersistedComposerImageAttachment[];
  assistantSelections: ComposerAssistantSelectionAttachment[];
  browserAnnotations: BrowserAnnotationDraft[];
  terminalContexts: TerminalContextDraft[];
  fileComments: FileCommentDraft[];
  pastedTexts: PastedTextDraft[];
  pullRequestContexts: PullRequestContextDraft[];
  skills: ProviderSkillReference[];
  mentions: ProviderMentionReference[];
}

/** A message taken out of the composer whose arrival at the server is not confirmed yet. */
export interface UnsentComposerMessage {
  messageId: MessageId;
  content: ComposerPromptHistorySavedDraft;
}

export type ComposerAssistantSelectionAttachment = ChatAssistantSelectionAttachment;

export type ModelSelectionByProviderInstance = Partial<Record<ProviderInstanceId, ModelSelection>>;

export interface QueuedComposerChatTurn {
  id: string;
  kind: "chat";
  createdAt: string;
  previewText: string;
  prompt: string;
  images: ComposerImageAttachment[];
  files: ComposerFileAttachment[];
  assistantSelections: ComposerAssistantSelectionAttachment[];
  browserAnnotations: BrowserAnnotationDraft[];
  terminalContexts: TerminalContextDraft[];
  fileComments: FileCommentDraft[];
  pastedTexts: PastedTextDraft[];
  pullRequestContexts: PullRequestContextDraft[];
  skills: ProviderSkillReference[];
  mentions: ProviderMentionReference[];
  selectedProvider: ProviderKind;
  selectedModel: string | null;
  selectedPromptEffort: string | null;
  modelSelection: ModelSelection;
  providerOptionsForDispatch?: ProviderStartOptions | undefined;
  enableComputerControl?: boolean | undefined;
  computerControlMode?: ComposerComputerControlMode | undefined;
  computerControlGeneration?: number | undefined;
  sourceProposedPlan?: NonNullable<OrchestrationLatestTurn["sourceProposedPlan"]> | undefined;
  runtimeMode: RuntimeMode;
  interactionMode: ProviderInteractionMode;
  envMode: DraftThreadEnvMode;
}

export interface RestoredComposerSourceProposedPlan {
  threadId: ThreadId;
  restoredPrompt: string;
  sourceProposedPlan: NonNullable<OrchestrationLatestTurn["sourceProposedPlan"]>;
}

export interface QueuedComposerPlanFollowUp {
  id: string;
  kind: "plan-follow-up";
  createdAt: string;
  previewText: string;
  text: string;
  interactionMode: "default" | "plan";
  selectedProvider: ProviderKind;
  selectedModel: string | null;
  selectedPromptEffort: string | null;
  modelSelection: ModelSelection;
  providerOptionsForDispatch?: ProviderStartOptions | undefined;
  enableComputerControl?: boolean | undefined;
  computerControlMode?: ComposerComputerControlMode | undefined;
  computerControlGeneration?: number | undefined;
  runtimeMode: RuntimeMode;
}

export type QueuedComposerTurn = QueuedComposerChatTurn | QueuedComposerPlanFollowUp;

export interface ComposerThreadDraftState {
  pendingUserInputDrafts?: Record<string, PendingUserInputRecoveryDraft>;
  prompt: string;
  // Non-null only while composer prompt-history browsing is active: the user's
  // real draft, kept safe while `prompt` temporarily holds a recalled history
  // entry. Restored (and cleared) when a browse is interrupted by a thread
  // switch or reload.
  promptHistorySavedDraft: ComposerPromptHistorySavedDraft | null;
  // Kept until the server has the message, so a failed send or a reload while it is
  // on its way gives the text back (see lib/unsentMessageRecovery.ts).
  unsentMessage?: UnsentComposerMessage | null;
  images: ComposerImageAttachment[];
  files: ComposerFileAttachment[];
  nonPersistedImageIds: string[];
  persistedAttachments: PersistedComposerImageAttachment[];
  assistantSelections: ComposerAssistantSelectionAttachment[];
  browserAnnotations: BrowserAnnotationDraft[];
  terminalContexts: TerminalContextDraft[];
  fileComments: FileCommentDraft[];
  pastedTexts: PastedTextDraft[];
  pullRequestContexts: PullRequestContextDraft[];
  skills: ProviderSkillReference[];
  mentions: ProviderMentionReference[];
  queuedTurns: QueuedComposerTurn[];
  // Turn the user stopped while this queue was waiting, and the turn whose stop or
  // failure the user acknowledged with Resume (see lib/queuedComposerPause.ts).
  queueStoppedTurnId?: string | null;
  queueResumedTurnId?: string | null;
  restoredSourceProposedPlan?: RestoredComposerSourceProposedPlan | null;
  modelSelectionByProvider: ModelSelectionByProviderInstance;
  activeProvider: ProviderInstanceId | null;
  // Per-thread provider start options staged for dispatch (e.g. a group's worker
  // routing defaults). Unset means the global settings-derived options apply.
  providerOptionsForDispatch?: ProviderStartOptions | undefined;
  runtimeMode: RuntimeMode | null;
  interactionMode: ProviderInteractionMode | null;
  enableComputerControl?: boolean | undefined;
  computerControlMode?: ComposerComputerControlMode | undefined;
  computerControlGeneration?: number | undefined;
}

export interface DraftThreadState {
  projectId: ProjectId;
  createdAt: string;
  runtimeMode: RuntimeMode;
  interactionMode: ProviderInteractionMode;
  entryPoint: ThreadPrimarySurface;
  branch: string | null;
  worktreePath: string | null;
  workingDirectory?: string | null;
  lastKnownPr?: OrchestrationThreadPullRequest | null;
  envMode: DraftThreadEnvMode;
  // Goal staged before the thread exists server-side; persisted via
  // `thread.meta.update` when the first send promotes the draft.
  goal?: string;
  isTemporary?: boolean;
  promotedTo?: ScopedThreadId;
}

export interface DraftThreadMutationOptions {
  branch?: string | null;
  worktreePath?: string | null;
  workingDirectory?: string | null;
  lastKnownPr?: OrchestrationThreadPullRequest | null;
  createdAt?: string;
  // Explicitly `| undefined`: callers forward a `ThreadWorkspacePatch`, whose `envMode` is
  // optional in the same way, and under `exactOptionalPropertyTypes` a bare `?:` would reject
  // that spread even though the value sets are identical ("local" | "worktree").
  envMode?: DraftThreadEnvMode | undefined;
  runtimeMode?: RuntimeMode;
  interactionMode?: ProviderInteractionMode;
  entryPoint?: ThreadPrimarySurface;
  isTemporary?: boolean;
  // Empty string clears the staged goal; undefined leaves it unchanged.
  goal?: string;
}

type DraftThreadCreatedAtMode = "accept-empty" | "preserve-existing-on-empty";

export interface ProjectDraftThread extends DraftThreadState {
  threadId: ScopedThreadId;
}

/** A project's draft thread addressed by the id the server knows it by (this computer only). */
export type LocalProjectDraftThread = Omit<ProjectDraftThread, "threadId"> & { threadId: ThreadId };

export function localProjectDraftThread(
  draft: ProjectDraftThread | null,
): LocalProjectDraftThread | null {
  const threadId = draft ? localThreadId(draft.threadId) : null;
  return draft && threadId ? { ...draft, threadId } : null;
}

export interface ComposerDraftStoreState {
  setPendingUserInputDrafts: (
    threadId: ScopedThreadId,
    drafts: Record<string, PendingUserInputRecoveryDraft>,
  ) => void;
  draftsByThreadId: Record<ScopedThreadId, ComposerThreadDraftState>;
  draftThreadsByThreadId: Record<ScopedThreadId, DraftThreadState>;
  projectDraftThreadIdByProjectId: Record<string, ScopedThreadId>;
  stickyModelSelectionByProvider: ModelSelectionByProviderInstance;
  stickyActiveProvider: ProviderInstanceId | null;
  getDraftThreadByProjectId: (
    projectId: ProjectId,
    entryPoint?: ThreadPrimarySurface,
  ) => ProjectDraftThread | null;
  getDraftThread: (threadId: ScopedThreadId) => DraftThreadState | null;
  setProjectDraftThreadId: (
    projectId: ProjectId,
    threadId: ScopedThreadId,
    options?: DraftThreadMutationOptions,
  ) => void;
  /**
   * Registers a standalone draft thread without claiming the project's
   * composer-draft mapping. Unlike setProjectDraftThreadId this never replaces
   * (and therefore never deletes) the mapped draft, so any number of standalone
   * drafts — e.g. kanban tasks — can coexist per project. Create-only: an
   * existing draft thread is left untouched.
   */
  registerDraftThread: (
    threadId: ScopedThreadId,
    options: {
      projectId: ProjectId;
      createdAt?: string;
      branch?: string | null;
      worktreePath?: string | null;
      workingDirectory?: string | null;
      envMode?: DraftThreadEnvMode;
      runtimeMode?: RuntimeMode;
      interactionMode?: ProviderInteractionMode;
      entryPoint?: ThreadPrimarySurface;
      isTemporary?: boolean;
    },
  ) => void;
  setDraftThreadContext: (
    threadId: ScopedThreadId,
    options: DraftThreadMutationOptions & { projectId?: ProjectId },
  ) => void;
  /**
   * Moves an existing draft into a project's primary draft slot while deleting
   * the draft that used to occupy that slot, if no other project still maps it.
   */
  moveDraftThreadToProject: (
    threadId: ScopedThreadId,
    projectId: ProjectId,
    options?: DraftThreadMutationOptions,
  ) => void;
  clearProjectDraftThreadId: (projectId: ProjectId, entryPoint?: ThreadPrimarySurface) => void;
  clearProjectDraftThreads: (projectId: ProjectId) => void;
  clearProjectDraftThreadById: (projectId: ProjectId, threadId: ScopedThreadId) => void;
  markDraftThreadPromoting: (threadId: ScopedThreadId, promotedTo?: ScopedThreadId) => void;
  finalizePromotedDraftThread: (threadId: ScopedThreadId) => void;
  clearDraftThread: (threadId: ScopedThreadId) => void;
  setStickyModelSelection: (modelSelection: ModelSelection | null | undefined) => void;
  setPrompt: (threadId: ScopedThreadId, prompt: string) => void;
  setPromptHistorySavedDraft: (
    threadId: ScopedThreadId,
    savedDraft: ComposerPromptHistorySavedDraft | null,
  ) => void;
  restorePromptHistorySavedDraft: (threadId: ScopedThreadId) => void;
  addPromptHistorySavedDraftImage: (
    threadId: ScopedThreadId,
    image: ComposerImageAttachment,
  ) => boolean;
  syncPromptHistorySavedDraftPersistedAttachments: (
    threadId: ScopedThreadId,
    attachments: PersistedComposerImageAttachment[],
  ) => Promise<ComposerAttachmentPersistenceResult>;
  setTerminalContexts: (threadId: ScopedThreadId, contexts: TerminalContextDraft[]) => void;
  setSkills: (threadId: ScopedThreadId, skills: ProviderSkillReference[]) => void;
  setMentions: (threadId: ScopedThreadId, mentions: ProviderMentionReference[]) => void;
  setModelSelection: (
    threadId: ScopedThreadId,
    modelSelection: ModelSelection | null | undefined,
  ) => void;
  /**
   * Records a per-provider default model without switching the draft's active
   * provider — used for seeds (group worker routing) that must not steal the
   * composer's provider pick.
   */
  seedModelSelection: (
    threadId: ScopedThreadId,
    modelSelection: ModelSelection | null | undefined,
  ) => void;
  setModelSelectionAndSticky: (threadId: ScopedThreadId, modelSelection: ModelSelection) => void;
  setProviderOptionsForDispatch: (
    threadId: ScopedThreadId,
    providerOptions: ProviderStartOptions | null | undefined,
  ) => void;
  setModelOptions: (
    threadId: ScopedThreadId,
    modelOptions: ProviderModelOptions | null | undefined,
  ) => void;
  /**
   * Seeds a fresh draft with the last-used model per provider. `pinned` (Settings' default model)
   * wins over those: it becomes the active selection of its provider.
   */
  applyStickyState: (threadId: ScopedThreadId, pinned?: ModelSelection | null) => void;
  setProviderModelOptions: (
    threadId: ScopedThreadId,
    provider: ProviderKind,
    nextProviderOptions: ProviderModelOptions[ProviderKind] | null | undefined,
    options?: {
      instanceId?: ProviderInstanceId | null;
      model?: string | null;
      persistSticky?: boolean;
    },
  ) => void;
  setRuntimeMode: (threadId: ScopedThreadId, runtimeMode: RuntimeMode | null | undefined) => void;
  setInteractionMode: (
    threadId: ScopedThreadId,
    interactionMode: ProviderInteractionMode | null | undefined,
  ) => void;
  setComputerControlMode: (
    threadId: ScopedThreadId,
    mode: ComposerComputerControlMode,
    options?: { revokeQueued?: boolean; generation?: number },
  ) => void;
  setEnableComputerControl: (threadId: ScopedThreadId, enabled: boolean) => void;
  enqueueQueuedTurn: (threadId: ScopedThreadId, queuedTurn: QueuedComposerTurn) => void;
  insertQueuedTurn: (
    threadId: ScopedThreadId,
    queuedTurn: QueuedComposerTurn,
    index: number,
  ) => void;
  removeQueuedTurn: (threadId: ScopedThreadId, queuedTurnId: string) => void;
  pauseQueuedTurnsAfterStop: (threadId: ScopedThreadId, stoppedTurnId: string | null) => void;
  resumeQueuedTurns: (threadId: ScopedThreadId, pausedTurnId: string | null) => void;
  addImage: (threadId: ScopedThreadId, image: ComposerImageAttachment) => boolean;
  addImages: (threadId: ScopedThreadId, images: ComposerImageAttachment[]) => number;
  removeImage: (threadId: ScopedThreadId, imageId: string) => void;
  removeAppSnapCapture: (captureId: string) => void;
  addFiles: (threadId: ScopedThreadId, files: ComposerFileAttachment[]) => number;
  removeFile: (threadId: ScopedThreadId, fileId: string) => void;
  addAssistantSelection: (
    threadId: ScopedThreadId,
    selection: ComposerAssistantSelectionAttachment,
  ) => boolean;
  removeAssistantSelection: (threadId: ScopedThreadId, selectionId: string) => void;
  clearAssistantSelections: (threadId: ScopedThreadId) => void;
  addBrowserAnnotation: (
    threadId: ScopedThreadId,
    annotation: Omit<BrowserAnnotationDraft, "ordinal"> & { ordinal?: number },
  ) => boolean;
  addBrowserAnnotations: (
    threadId: ScopedThreadId,
    annotations: ReadonlyArray<Omit<BrowserAnnotationDraft, "ordinal"> & { ordinal?: number }>,
  ) => number;
  removeBrowserAnnotation: (threadId: ScopedThreadId, annotationId: string) => void;
  clearBrowserAnnotations: (threadId: ScopedThreadId) => void;
  addFileComment: (threadId: ScopedThreadId, comment: FileCommentDraft) => boolean;
  removeFileComment: (threadId: ScopedThreadId, commentId: string) => void;
  clearFileComments: (threadId: ScopedThreadId) => void;
  addPastedTexts: (threadId: ScopedThreadId, pastedTexts: PastedTextDraft[]) => void;
  removePastedText: (threadId: ScopedThreadId, pastedTextId: string) => void;
  clearPastedTexts: (threadId: ScopedThreadId) => void;
  addPullRequestContext: (threadId: ScopedThreadId, context: PullRequestContextDraft) => boolean;
  removePullRequestContext: (threadId: ScopedThreadId, contextId: string) => void;
  clearPullRequestContexts: (threadId: ScopedThreadId) => void;
  insertTerminalContext: (
    threadId: ScopedThreadId,
    prompt: string,
    context: TerminalContextDraft,
    index: number,
  ) => boolean;
  addTerminalContext: (threadId: ScopedThreadId, context: TerminalContextDraft) => void;
  addTerminalContexts: (threadId: ScopedThreadId, contexts: TerminalContextDraft[]) => void;
  removeTerminalContext: (threadId: ScopedThreadId, contextId: string) => void;
  clearTerminalContexts: (threadId: ScopedThreadId) => void;
  clearPersistedAttachments: (threadId: ScopedThreadId) => void;
  syncPersistedAttachments: (
    threadId: ScopedThreadId,
    attachments: PersistedComposerImageAttachment[],
  ) => Promise<ComposerAttachmentPersistenceResult>;
  copyTransferableComposerState: (
    sourceThreadId: ScopedThreadId,
    targetThreadId: ScopedThreadId,
  ) => void;
  setRestoredSourceProposedPlan: (
    threadId: ScopedThreadId,
    source: RestoredComposerSourceProposedPlan | null,
  ) => void;
  clearComposerContent: (
    threadId: ScopedThreadId,
    options?: {
      readonly preservePreviewUrls?: boolean;
      /** Keep the cleared content under this message until it is known to have arrived. */
      readonly keepUnsent?: { readonly messageId: MessageId; readonly prompt: string };
    },
  ) => void;
  /** The server has the message: drop the copy kept for it. */
  forgetUnsentMessage: (threadId: ScopedThreadId, messageId: MessageId) => void;
  /** The message never arrived: put it back in front of anything typed since. */
  restoreUnsentMessage: (threadId: ScopedThreadId, messageId: MessageId) => boolean;
  /** Puts `content` in front of what the user is writing, and returns both as one. */
  prependComposerContent: (
    threadId: ScopedThreadId,
    content: ComposerPromptHistorySavedDraft,
  ) => ComposerPromptHistorySavedDraft;
}

export function projectDraftThreadMappingKey(
  projectId: ProjectId,
  entryPoint: ThreadPrimarySurface = "chat",
): string {
  return entryPoint === "terminal"
    ? `${projectId}${TERMINAL_DRAFT_THREAD_MAPPING_SUFFIX}`
    : projectId;
}

export function projectDraftThreadEntryPointFromKey(key: string): ThreadPrimarySurface {
  return key.endsWith(TERMINAL_DRAFT_THREAD_MAPPING_SUFFIX) ? "terminal" : "chat";
}

export function projectIdFromDraftThreadMappingKey(key: string): ProjectId {
  return (
    key.endsWith(TERMINAL_DRAFT_THREAD_MAPPING_SUFFIX)
      ? key.slice(0, -TERMINAL_DRAFT_THREAD_MAPPING_SUFFIX.length)
      : key
  ) as ProjectId;
}

function resolveDraftThreadCreatedAt(input: {
  createdAt: string | undefined;
  existingThread: DraftThreadState | undefined;
  mode: DraftThreadCreatedAtMode;
}): string {
  if (input.createdAt === undefined) {
    return input.existingThread?.createdAt ?? new Date().toISOString();
  }
  if (input.mode === "preserve-existing-on-empty") {
    return input.createdAt || input.existingThread?.createdAt || new Date().toISOString();
  }
  return input.createdAt;
}

export function buildDraftThreadState(input: {
  projectId: ProjectId;
  existingThread?: DraftThreadState | undefined;
  options?: DraftThreadMutationOptions | undefined;
  createdAtMode: DraftThreadCreatedAtMode;
}): DraftThreadState {
  const { existingThread, options } = input;
  const nextWorktreePath =
    options?.worktreePath === undefined
      ? (existingThread?.worktreePath ?? null)
      : (options.worktreePath ?? null);
  const nextEntryPoint = normalizeDraftThreadEntryPoint(
    options?.entryPoint,
    existingThread?.entryPoint ?? "chat",
  );
  const nextIsTemporary =
    options?.isTemporary === true
      ? true
      : options?.isTemporary === false
        ? false
        : existingThread?.isTemporary === true;
  const nextPromotedTo = existingThread?.promotedTo;
  const nextGoal =
    options?.goal === undefined ? existingThread?.goal : options.goal.trim() || undefined;

  return {
    projectId: input.projectId,
    createdAt: resolveDraftThreadCreatedAt({
      createdAt: options?.createdAt,
      existingThread,
      mode: input.createdAtMode,
    }),
    runtimeMode: options?.runtimeMode ?? existingThread?.runtimeMode ?? DEFAULT_RUNTIME_MODE,
    interactionMode:
      options?.interactionMode ?? existingThread?.interactionMode ?? DEFAULT_INTERACTION_MODE,
    entryPoint: nextEntryPoint,
    branch:
      options?.branch === undefined ? (existingThread?.branch ?? null) : (options.branch ?? null),
    worktreePath: nextWorktreePath,
    workingDirectory:
      options?.workingDirectory === undefined
        ? (existingThread?.workingDirectory ?? null)
        : (options.workingDirectory ?? null),
    lastKnownPr:
      options?.lastKnownPr === undefined
        ? (existingThread?.lastKnownPr ?? null)
        : (options.lastKnownPr ?? null),
    envMode:
      options?.envMode ?? (nextWorktreePath ? "worktree" : (existingThread?.envMode ?? "local")),
    ...(nextGoal ? { goal: nextGoal } : {}),
    ...(nextIsTemporary ? { isTemporary: true } : {}),
    ...(nextPromotedTo ? { promotedTo: nextPromotedTo } : {}),
  };
}

export function draftThreadStatesEqual(
  left: DraftThreadState | undefined,
  right: DraftThreadState,
): boolean {
  if (!left) {
    return false;
  }

  return (
    left.projectId === right.projectId &&
    left.createdAt === right.createdAt &&
    left.runtimeMode === right.runtimeMode &&
    left.interactionMode === right.interactionMode &&
    left.entryPoint === right.entryPoint &&
    left.branch === right.branch &&
    left.worktreePath === right.worktreePath &&
    (left.workingDirectory ?? null) === (right.workingDirectory ?? null) &&
    Equal.equals(left.lastKnownPr ?? null, right.lastKnownPr ?? null) &&
    left.envMode === right.envMode &&
    (left.goal ?? "") === (right.goal ?? "") &&
    (left.isTemporary === true) === (right.isTemporary === true) &&
    left.promotedTo === right.promotedTo
  );
}

export function removeProjectDraftMappingsForThread(
  projectDraftThreadIdByProjectId: Record<string, ScopedThreadId>,
  threadId: ScopedThreadId,
): Record<string, ScopedThreadId> {
  let nextProjectDraftThreadIdByProjectId = projectDraftThreadIdByProjectId;
  for (const [mappingKey, mappedThreadId] of Object.entries(projectDraftThreadIdByProjectId)) {
    if (mappedThreadId !== threadId) {
      continue;
    }
    if (nextProjectDraftThreadIdByProjectId === projectDraftThreadIdByProjectId) {
      nextProjectDraftThreadIdByProjectId = { ...projectDraftThreadIdByProjectId };
    }
    delete nextProjectDraftThreadIdByProjectId[mappingKey];
  }
  return nextProjectDraftThreadIdByProjectId;
}

export function createEmptyThreadDraft(): ComposerThreadDraftState {
  return {
    prompt: "",
    promptHistorySavedDraft: null,
    images: [],
    files: [],
    nonPersistedImageIds: [],
    persistedAttachments: [],
    assistantSelections: [],
    browserAnnotations: [],
    terminalContexts: [],
    fileComments: [],
    pastedTexts: [],
    pullRequestContexts: [],
    skills: [],
    mentions: [],
    queuedTurns: [],
    restoredSourceProposedPlan: null,
    modelSelectionByProvider: {},
    activeProvider: null,
    runtimeMode: null,
    interactionMode: null,
    // Tri-state: undefined means "no explicit choice". A chat that has not
    // started yet then follows the machine-wide computerControlEnabled
    // setting (off by default), including while permission setup is needed; its
    // first send records the resolved value here so later setting changes leave
    // the chat alone. A chat with turns and no recorded choice is off.
    enableComputerControl: undefined,
  };
}

export function terminalContextDedupKey(context: TerminalContextDraft): string {
  return `${context.terminalId}\u0000${context.lineStart}\u0000${context.lineEnd}`;
}

export function assistantSelectionDedupKey(
  selection: Pick<ComposerAssistantSelectionAttachment, "assistantMessageId" | "text">,
): string {
  return `${selection.assistantMessageId}\u0000${selection.text}`;
}

export function normalizeAssistantSelection(
  selection: Pick<ComposerAssistantSelectionAttachment, "id" | "assistantMessageId" | "text">,
): ComposerAssistantSelectionAttachment | null {
  const normalized = normalizeAssistantSelectionAttachment(selection);
  if (!normalized) {
    return null;
  }
  return {
    type: "assistant-selection",
    ...selection,
    assistantMessageId: normalized.assistantMessageId,
    text: normalized.text,
  };
}

export function normalizeAssistantSelections(
  selections: ReadonlyArray<
    Pick<ComposerAssistantSelectionAttachment, "id" | "assistantMessageId" | "text">
  >,
): ComposerAssistantSelectionAttachment[] {
  const normalizedSelections: ComposerAssistantSelectionAttachment[] = [];
  const existingIds = new Set<string>();
  const existingDedupKeys = new Set<string>();

  for (const selection of selections) {
    const normalizedSelection = normalizeAssistantSelection(selection);
    if (!normalizedSelection) {
      continue;
    }
    const dedupKey = assistantSelectionDedupKey(normalizedSelection);
    if (existingIds.has(normalizedSelection.id) || existingDedupKeys.has(dedupKey)) {
      continue;
    }
    normalizedSelections.push(normalizedSelection);
    existingIds.add(normalizedSelection.id);
    existingDedupKeys.add(dedupKey);
  }

  return normalizedSelections;
}

export function fileCommentDedupKey(comment: FileCommentSelection): string {
  return JSON.stringify([comment.path, comment.startLine, comment.endLine, comment.text]);
}

export function normalizeFileComment(comment: FileCommentDraft): FileCommentDraft | null {
  const normalized = normalizeFileCommentSelection(comment);
  if (!normalized) {
    return null;
  }
  return {
    id: comment.id,
    ...normalized,
  };
}

export function normalizeFileComments(
  comments: ReadonlyArray<FileCommentDraft>,
): FileCommentDraft[] {
  const normalizedComments: FileCommentDraft[] = [];
  const existingIds = new Set<string>();
  const existingDedupKeys = new Set<string>();

  for (const comment of comments) {
    const normalizedComment = normalizeFileComment(comment);
    if (!normalizedComment) {
      continue;
    }
    const dedupKey = fileCommentDedupKey(normalizedComment);
    if (existingIds.has(normalizedComment.id) || existingDedupKeys.has(dedupKey)) {
      continue;
    }
    normalizedComments.push(normalizedComment);
    existingIds.add(normalizedComment.id);
    existingDedupKeys.add(dedupKey);
  }

  return normalizedComments;
}

function normalizePastedText(pasted: PastedTextDraft): PastedTextDraft | null {
  const text = normalizePastedTextContent(pasted.text);
  if (pasted.id.length === 0 || text.length === 0) {
    return null;
  }
  return {
    id: pasted.id,
    createdAt: pasted.createdAt,
    text,
    lineCount: countPastedTextLines(text),
    charCount: text.length,
  };
}

export function normalizePastedTexts(
  pastedTexts: ReadonlyArray<PastedTextDraft>,
): PastedTextDraft[] {
  const normalizedPastedTexts: PastedTextDraft[] = [];
  const existingIds = new Set<string>();
  for (const pasted of pastedTexts) {
    const normalized = normalizePastedText(pasted);
    if (!normalized || existingIds.has(normalized.id)) {
      continue;
    }
    normalizedPastedTexts.push(normalized);
    existingIds.add(normalized.id);
  }
  return normalizedPastedTexts;
}

type PersistedPastedTextDraft = Pick<PastedTextDraft, "id" | "createdAt" | "text">;

export function hydratePastedTextsFromPersisted(
  persisted: ReadonlyArray<PersistedPastedTextDraft> | undefined,
): PastedTextDraft[] {
  if (!persisted || persisted.length === 0) {
    return [];
  }
  return normalizePastedTexts(persisted.map((entry) => createPastedTextDraft(entry)));
}

export function normalizeTerminalContextForThread(
  threadId: ScopedThreadId,
  context: TerminalContextDraft,
): TerminalContextDraft | null {
  // The context records its own thread by the id the server knows it by.
  const { threadId: rawThreadId } = unscopeThread(threadId);
  const terminalId = context.terminalId.trim();
  const terminalLabel = context.terminalLabel.trim();
  if (terminalId.length === 0 || terminalLabel.length === 0) {
    return null;
  }
  const lineStart = Math.max(1, Math.floor(context.lineStart));
  const lineEnd = Math.max(lineStart, Math.floor(context.lineEnd));
  return {
    ...context,
    threadId: rawThreadId,
    terminalId,
    terminalLabel,
    lineStart,
    lineEnd,
    text: normalizeTerminalContextText(context.text),
  };
}

export function normalizeTerminalContextsForThread(
  threadId: ScopedThreadId,
  contexts: ReadonlyArray<TerminalContextDraft>,
): TerminalContextDraft[] {
  const existingIds = new Set<string>();
  const existingDedupKeys = new Set<string>();
  const normalizedContexts: TerminalContextDraft[] = [];

  for (const context of contexts) {
    const normalizedContext = normalizeTerminalContextForThread(threadId, context);
    if (!normalizedContext) {
      continue;
    }
    const dedupKey = terminalContextDedupKey(normalizedContext);
    if (existingIds.has(normalizedContext.id) || existingDedupKeys.has(dedupKey)) {
      continue;
    }
    normalizedContexts.push(normalizedContext);
    existingIds.add(normalizedContext.id);
    existingDedupKeys.add(dedupKey);
  }

  return normalizedContexts;
}

export function captureComposerPromptHistorySavedDraft(input: {
  threadId: ScopedThreadId;
  draft: ComposerThreadDraftState;
  prompt: string;
}): ComposerPromptHistorySavedDraft {
  const { threadId, draft, prompt } = input;
  return {
    prompt,
    // Keep the same image objects here: ownership moves from visible composer to saved snapshot.
    images: [...draft.images],
    files: [...draft.files],
    nonPersistedImageIds: [...draft.nonPersistedImageIds],
    persistedAttachments: [...draft.persistedAttachments],
    assistantSelections: normalizeAssistantSelections(draft.assistantSelections),
    browserAnnotations: normalizeBrowserAnnotations(draft.browserAnnotations),
    terminalContexts: normalizeTerminalContextsForThread(threadId, draft.terminalContexts),
    fileComments: normalizeFileComments(draft.fileComments),
    pastedTexts: normalizePastedTexts(draft.pastedTexts),
    pullRequestContexts: normalizePullRequestContexts(draft.pullRequestContexts),
    skills: [...draft.skills],
    mentions: [...draft.mentions],
  };
}

export function buildTransferredComposerDraft(input: {
  sourceDraft: ComposerThreadDraftState;
  targetDraft: ComposerThreadDraftState | undefined;
  targetThreadId: ScopedThreadId;
}): ComposerThreadDraftState {
  const { sourceDraft, targetDraft, targetThreadId } = input;
  const base = targetDraft ?? createEmptyThreadDraft();
  return {
    ...base,
    prompt: sourceDraft.prompt,
    promptHistorySavedDraft: clonePromptHistorySavedDraft(
      sourceDraft.promptHistorySavedDraft,
      targetThreadId,
    ),
    images: sourceDraft.images.map(cloneComposerImageAttachment),
    files: [...sourceDraft.files],
    nonPersistedImageIds: [...sourceDraft.nonPersistedImageIds],
    persistedAttachments: [...sourceDraft.persistedAttachments],
    assistantSelections: normalizeAssistantSelections(sourceDraft.assistantSelections),
    browserAnnotations: normalizeBrowserAnnotations(sourceDraft.browserAnnotations),
    terminalContexts: normalizeTerminalContextsForThread(
      targetThreadId,
      sourceDraft.terminalContexts,
    ),
    fileComments: normalizeFileComments(sourceDraft.fileComments),
    pastedTexts: normalizePastedTexts(sourceDraft.pastedTexts),
    pullRequestContexts: normalizePullRequestContexts(sourceDraft.pullRequestContexts),
    skills: [...sourceDraft.skills],
    mentions: [...sourceDraft.mentions],
    enableComputerControl: sourceDraft.enableComputerControl,
    computerControlMode: sourceDraft.computerControlMode,
    // Revocation generations belong to the target thread, never the copied prompt.
    computerControlGeneration: base.computerControlGeneration ?? 0,
    restoredSourceProposedPlan: null,
  };
}

export function cloneComposerImageAttachment(
  image: ComposerImageAttachment,
): ComposerImageAttachment {
  if (typeof URL === "undefined" || !image.previewUrl.startsWith("blob:")) {
    return image;
  }
  try {
    return {
      ...image,
      previewUrl: URL.createObjectURL(image.file),
    };
  } catch {
    return image;
  }
}

function clonePromptHistorySavedDraft(
  savedDraft: ComposerPromptHistorySavedDraft | null,
  targetThreadId: ScopedThreadId,
): ComposerPromptHistorySavedDraft | null {
  if (!savedDraft) {
    return null;
  }
  return {
    prompt: savedDraft.prompt,
    images: savedDraft.images.map(cloneComposerImageAttachment),
    files: [...savedDraft.files],
    nonPersistedImageIds: [...savedDraft.nonPersistedImageIds],
    persistedAttachments: [...savedDraft.persistedAttachments],
    assistantSelections: normalizeAssistantSelections(savedDraft.assistantSelections),
    browserAnnotations: normalizeBrowserAnnotations(savedDraft.browserAnnotations),
    terminalContexts: normalizeTerminalContextsForThread(
      targetThreadId,
      savedDraft.terminalContexts,
    ),
    fileComments: normalizeFileComments(savedDraft.fileComments),
    pastedTexts: normalizePastedTexts(savedDraft.pastedTexts),
    pullRequestContexts: normalizePullRequestContexts(savedDraft.pullRequestContexts),
    skills: [...savedDraft.skills],
    mentions: [...savedDraft.mentions],
  };
}

/** The composer fields of a draft, without its queue, model or mode choices. */
export function captureComposerContent(
  draft: ComposerPromptHistorySavedDraft,
  prompt: string,
): ComposerPromptHistorySavedDraft {
  return {
    prompt,
    images: draft.images,
    files: draft.files,
    nonPersistedImageIds: draft.nonPersistedImageIds,
    persistedAttachments: draft.persistedAttachments,
    assistantSelections: draft.assistantSelections,
    browserAnnotations: draft.browserAnnotations,
    terminalContexts: draft.terminalContexts,
    fileComments: draft.fileComments,
    pastedTexts: draft.pastedTexts,
    pullRequestContexts: draft.pullRequestContexts,
    skills: draft.skills,
    mentions: draft.mentions,
  };
}

/**
 * Puts `earlier` in front of `later` without dropping either. The attachment limit is not
 * applied here: sending checks it, and cutting files silently would lose them.
 */
export function mergeComposerContent(
  threadId: ScopedThreadId,
  earlier: ComposerPromptHistorySavedDraft,
  later: ComposerPromptHistorySavedDraft,
): ComposerPromptHistorySavedDraft {
  const terminalContexts = normalizeTerminalContextsForThread(threadId, [
    ...earlier.terminalContexts,
    ...later.terminalContexts,
  ]);
  const laterImageIds = new Set(later.images.map((image) => image.id));
  const laterAttachmentIds = new Set(later.persistedAttachments.map((entry) => entry.id));
  const prompt = [earlier.prompt, later.prompt].filter((text) => text.length > 0).join("\n\n");
  return {
    prompt: ensureInlineTerminalContextPlaceholders(prompt, terminalContexts.length),
    images: [
      ...earlier.images
        .filter((image) => !laterImageIds.has(image.id))
        .map(cloneComposerImageAttachment),
      ...later.images,
    ],
    files: [...earlier.files, ...later.files],
    nonPersistedImageIds: [
      ...new Set([...earlier.nonPersistedImageIds, ...later.nonPersistedImageIds]),
    ],
    persistedAttachments: [
      ...earlier.persistedAttachments.filter((entry) => !laterAttachmentIds.has(entry.id)),
      ...later.persistedAttachments,
    ],
    assistantSelections: normalizeAssistantSelections([
      ...earlier.assistantSelections,
      ...later.assistantSelections,
    ]),
    browserAnnotations: normalizeBrowserAnnotations([
      ...earlier.browserAnnotations,
      ...later.browserAnnotations,
    ]),
    terminalContexts,
    fileComments: normalizeFileComments([...earlier.fileComments, ...later.fileComments]),
    pastedTexts: normalizePastedTexts([...earlier.pastedTexts, ...later.pastedTexts]),
    pullRequestContexts: normalizePullRequestContexts([
      ...earlier.pullRequestContexts,
      ...later.pullRequestContexts,
    ]),
    skills: [...earlier.skills, ...later.skills],
    mentions: [...earlier.mentions, ...later.mentions],
  };
}

export function shouldRemoveDraft(draft: ComposerThreadDraftState): boolean {
  return (
    Object.keys(draft.pendingUserInputDrafts ?? {}).length === 0 &&
    draft.prompt.length === 0 &&
    draft.promptHistorySavedDraft === null &&
    draft.unsentMessage == null &&
    draft.images.length === 0 &&
    draft.files.length === 0 &&
    draft.persistedAttachments.length === 0 &&
    draft.assistantSelections.length === 0 &&
    draft.browserAnnotations.length === 0 &&
    draft.terminalContexts.length === 0 &&
    draft.fileComments.length === 0 &&
    draft.pastedTexts.length === 0 &&
    draft.pullRequestContexts.length === 0 &&
    draft.skills.length === 0 &&
    draft.mentions.length === 0 &&
    draft.queuedTurns.length === 0 &&
    draft.restoredSourceProposedPlan == null &&
    Object.keys(draft.modelSelectionByProvider).length === 0 &&
    draft.activeProvider === null &&
    draft.providerOptionsForDispatch == null &&
    draft.runtimeMode === null &&
    draft.interactionMode === null &&
    // An explicit false is still content: it records the user's choice to keep
    // computer control off in this chat when the new-chat default is on.
    draft.enableComputerControl === undefined &&
    draft.computerControlMode === undefined
  );
}

/** Compare cleanup ownership without treating image persistence bookkeeping as an edit. */
export function composerDraftsMatchForCleanup(
  current: ComposerThreadDraftState | null | undefined,
  captured: ComposerThreadDraftState | null | undefined,
): boolean {
  if (current === captured) return true;
  if (!current || !captured) return false;
  const {
    persistedAttachments: currentPersisted,
    nonPersistedImageIds: _currentIds,
    ...currentState
  } = current;
  const {
    persistedAttachments: capturedPersisted,
    nonPersistedImageIds: _capturedIds,
    ...capturedState
  } = captured;
  // Keep identities for every actual content field, including File objects, and for
  // model/runtime/queue changes: failed-create rollback removes the whole draft.
  if (!shallow(currentState, capturedState)) return false;
  // Persisted-only images are still recoverable content before hydration. Ignore
  // metadata churn only for images already represented by the identical live array.
  const liveImageIds = new Set(captured.images.map((image) => image.id));
  return shallow(
    currentPersisted.filter((attachment) => !liveImageIds.has(attachment.id)),
    capturedPersisted.filter((attachment) => !liveImageIds.has(attachment.id)),
  );
}

/** Whether a draft carries anything besides its prompt text that a turn would send. */
export function composerDraftHasAttachments(
  draft: Pick<
    ComposerThreadDraftState,
    | "files"
    | "images"
    | "persistedAttachments"
    | "terminalContexts"
    | "assistantSelections"
    | "fileComments"
  > &
    Partial<Pick<ComposerThreadDraftState, "browserAnnotations">>,
): boolean {
  return (
    draft.images.length > 0 ||
    draft.files.length > 0 ||
    draft.persistedAttachments.length > 0 ||
    draft.terminalContexts.some((context) => context.text.trim().length > 0) ||
    draft.assistantSelections.length > 0 ||
    (draft.browserAnnotations?.length ?? 0) > 0 ||
    draft.fileComments.length > 0
  );
}

/**
 * Whether a draft holds anything the user has not sent: text, attachments, collapsed
 * pasted text, or pull-request context cards. The draft dispatch path does not carry the
 * last two, so a surface that sends into an existing chat must refuse while they exist.
 */
export function composerDraftHasUnsentContent(
  draft: Parameters<typeof composerDraftHasAttachments>[0] &
    Pick<ComposerThreadDraftState, "prompt" | "pastedTexts" | "pullRequestContexts">,
): boolean {
  return (
    draft.prompt.trim().length > 0 ||
    composerDraftHasAttachments(draft) ||
    draft.pastedTexts.length > 0 ||
    draft.pullRequestContexts.length > 0
  );
}

/**
 * Whether a chat's composer holds a message the user started and left unsent. While
 * prompt history is being browsed, `prompt` holds a recalled entry, so the saved real
 * draft decides instead.
 */
export function composerThreadDraftIsPending(draft: ComposerThreadDraftState): boolean {
  return composerDraftHasUnsentContent(draft.promptHistorySavedDraft ?? draft);
}

/** Longest draft excerpt a hover preview shows; the card also clamps it to a few lines. */
export const COMPOSER_DRAFT_PREVIEW_MAX_CHARS = 280;

/**
 * Single-line excerpt of a chat's unsent prompt for compact previews, or null when the
 * draft holds no text. Inline context placeholders are dropped and whitespace collapsed.
 */
export function composerThreadDraftPreviewText(
  draft: ComposerThreadDraftState | undefined,
): string | null {
  if (!draft) return null;
  const text = (draft.promptHistorySavedDraft ?? draft).prompt
    .replaceAll(INLINE_TERMINAL_CONTEXT_PLACEHOLDER, " ")
    .replace(/\s+/g, " ")
    .trim();
  if (text.length === 0) return null;
  return text.length > COMPOSER_DRAFT_PREVIEW_MAX_CHARS
    ? `${text.slice(0, COMPOSER_DRAFT_PREVIEW_MAX_CHARS).trimEnd()}…`
    : text;
}

/** Thread ids with a pending draft, sorted so shallow selectors stay stable while typing. */
export function selectThreadIdsWithPendingDraft(
  state: Pick<ComposerDraftStoreState, "draftsByThreadId">,
): ScopedThreadId[] {
  const threadIds: ScopedThreadId[] = [];
  for (const [threadId, draft] of Object.entries(state.draftsByThreadId)) {
    if (composerThreadDraftIsPending(draft)) threadIds.push(threadId as ScopedThreadId);
  }
  return threadIds.toSorted();
}

export function normalizeDraftThreadEntryPoint(
  value: unknown,
  fallback: ThreadPrimarySurface = "chat",
) {
  return value === "terminal" || value === "chat" ? value : fallback;
}

const EMPTY_IMAGES: ComposerImageAttachment[] = [];
const EMPTY_FILES: ComposerFileAttachment[] = [];
const EMPTY_IDS: string[] = [];
const EMPTY_PERSISTED_ATTACHMENTS: PersistedComposerImageAttachment[] = [];
const EMPTY_TERMINAL_CONTEXTS: TerminalContextDraft[] = [];
const EMPTY_BROWSER_ANNOTATIONS: BrowserAnnotationDraft[] = [];
const EMPTY_PASTED_TEXTS: PastedTextDraft[] = [];
const EMPTY_PULL_REQUEST_CONTEXTS: PullRequestContextDraft[] = [];
const EMPTY_SKILLS: ProviderSkillReference[] = [];
const EMPTY_MENTIONS: ProviderMentionReference[] = [];
const EMPTY_QUEUED_TURNS: QueuedComposerTurn[] = [];
Object.freeze(EMPTY_IMAGES);
Object.freeze(EMPTY_FILES);
Object.freeze(EMPTY_IDS);
Object.freeze(EMPTY_PERSISTED_ATTACHMENTS);
Object.freeze(EMPTY_TERMINAL_CONTEXTS);
Object.freeze(EMPTY_BROWSER_ANNOTATIONS);
Object.freeze(EMPTY_PASTED_TEXTS);
Object.freeze(EMPTY_PULL_REQUEST_CONTEXTS);
Object.freeze(EMPTY_SKILLS);
Object.freeze(EMPTY_MENTIONS);
Object.freeze(EMPTY_QUEUED_TURNS);
const EMPTY_MODEL_SELECTION_BY_PROVIDER: ModelSelectionByProviderInstance = Object.freeze({});

const EMPTY_THREAD_DRAFT = Object.freeze<ComposerThreadDraftState>({
  prompt: "",
  promptHistorySavedDraft: null,
  images: EMPTY_IMAGES,
  files: EMPTY_FILES,
  nonPersistedImageIds: EMPTY_IDS,
  persistedAttachments: EMPTY_PERSISTED_ATTACHMENTS,
  assistantSelections: [],
  browserAnnotations: EMPTY_BROWSER_ANNOTATIONS,
  terminalContexts: EMPTY_TERMINAL_CONTEXTS,
  fileComments: [],
  pastedTexts: EMPTY_PASTED_TEXTS,
  pullRequestContexts: EMPTY_PULL_REQUEST_CONTEXTS,
  skills: EMPTY_SKILLS,
  mentions: EMPTY_MENTIONS,
  queuedTurns: EMPTY_QUEUED_TURNS,
  restoredSourceProposedPlan: null,
  modelSelectionByProvider: EMPTY_MODEL_SELECTION_BY_PROVIDER,
  activeProvider: null,
  runtimeMode: null,
  interactionMode: null,
  enableComputerControl: undefined,
});

export function selectComposerThreadDraft(
  state: Pick<ComposerDraftStoreState, "draftsByThreadId">,
  threadId: ScopedThreadId,
): ComposerThreadDraftState {
  return state.draftsByThreadId[threadId] ?? EMPTY_THREAD_DRAFT;
}
