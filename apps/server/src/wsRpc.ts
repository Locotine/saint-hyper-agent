import { EditorDebugService } from "./editor/debugService";
import { EditorLanguageService } from "./editor/languageService";
import { EditorDebug } from "./editor/Services/EditorDebug";
import { EditorLanguage } from "./editor/Services/EditorLanguage";
import { requireNativeEditor } from "./editor/nativeEditorGate";
import { readEventLoopStatus } from "./eventLoopMonitor";
import { makeGitActionRunner } from "./git/gitActionRunner";
import { AgentGatewaySessionRegistry } from "./agentGateway/Services/AgentGatewaySessionRegistry";
import { execFile } from "node:child_process";

import {
  CommandId,
  COMPUTER_WS_METHODS,
  TASKS_UNAVAILABLE_ERROR_CODE,
  DEFAULT_TERMINAL_ID,
  DEVICE_WS_METHODS,
  ORCHESTRATION_WS_METHODS,
  ORCHESTRATION_STREAM_OVERFLOW_CODE,
  ThreadId,
  WS_BOOTSTRAP_METHOD,
  WS_BOOTSTRAP_PATH,
  WS_FEATURE_PATH,
  WS_NEGOTIATE_HTTP_PATH,
  WS_METHODS,
  WsBootstrapRpcGroup,
  WsCompatibilityError,
  WsComputerRpcGroup,
  WsDeviceRpcGroup,
  WsFeatureRpcGroup,
  UI_SYNC_WS_METHODS,
  WsAutomationTodoRpcGroup,
  WsUiSyncRpcGroup,
  WsProjectAgentRpcGroup,
  WsHyperAgentRpcGroup,
  WsRpcError,
  PullRequestsUnavailableError,
  ServerProviderUpdateError,
  type AutomationListResult,
  type AutomationStreamEvent,
  type DeviceEvent,
  type ComputerEvent,
  type GitRemoveWorktreeInput,
  type GitHubProjectProvisionProgressEvent,
  type GitWorktreeSetupProgressEvent,
  type ModelSelection,
  type OrchestrationCommand,
  type OrchestrationEvent,
  type OrchestrationProject,
  type ProjectDevServerEvent,
  type ProviderStartOptions,
  type OrchestrationShellStreamEvent,
  type OrchestrationShellStreamItem,
  type ProjectId,
  type OrchestrationThreadDetailSnapshot,
  type OrchestrationThreadStreamItem,
  type ServerConfigStreamEvent,
  type ServerDiagnosticsResult,
  type ServerLifecycleStreamEvent,
  type ServerSettings,
  type TerminalEvent,
  type TodoStreamEvent,
} from "@saint/contracts";
import { clamp } from "effect/Number";
import {
  Deferred,
  Effect,
  FileSystem,
  Layer,
  Option,
  Path,
  Queue,
  Schema,
  Scope,
  Stream,
} from "effect";
import { Headers, HttpRouter, HttpServerRequest, HttpServerResponse } from "effect/unstable/http";
import { RpcMiddleware, RpcSchema, RpcSerialization, RpcServer } from "effect/unstable/rpc";

import { AutomationService } from "./automation/Services/AutomationService";
import { TodoService } from "./todo/Services/TodoService";
import { UiSyncService } from "./uiSync/Services/UiSyncService";
import { makeInMemoryUiSyncService } from "./uiSync/Layers/UiSyncService";
import { isServerBetaFeatureEnabled } from "./betaFeatureGate";
import { readInlineVisual } from "./inlineVisualStore";
import { INLINE_VISUALS_BETA_FEATURE } from "@saint/shared/betaFeatures";
import { ProjectAgentService } from "./projectAgent/Services/ProjectAgentService";
import { isGroupCoordinatorHostProject } from "./projectAgent/groupCoordinatorHost";
import {
  GROUPS_BETA_ONLY_MESSAGE,
  isGroupProjectCommand,
  isServerGroupsEnabled,
} from "./projectAgent/groupsBetaGate";
import {
  assertLibraryRootLocation,
  createLibraryDirectory,
  deleteLibraryEntry,
  ensureLibraryRepo,
  listLibraryEntries,
  normalizeLibraryRelativePath,
  renameLibraryEntry,
  resolveLibraryRoot,
} from "./projectAgent/libraryStore";
import {
  commitLibraryChange,
  libraryHistory,
  pushLibraryIfConfigured,
  readLibraryPushStatus,
  restoreLibraryEntry,
  withLibraryQueue,
  withLibraryRootLock,
} from "./projectAgent/libraryGit";
import { ProjectAgentRepository } from "./persistence/Services/ProjectAgentRepository";
import { authErrorResponse, makeEffectAuthRequest } from "./auth/effectHttp";
import {
  ServerAuth,
  type AuthError,
  type AuthRequest,
  type AuthenticatedSession,
  type ServerAuthShape,
} from "./auth/Services/ServerAuth";
import { SessionCredentialService } from "./auth/Services/SessionCredentialService";
import { CheckpointDiffQuery } from "./checkpointing/Services/CheckpointDiffQuery";
import { resolveThreadWorkspaceCwd } from "./checkpointing/Utils";
import { ServerConfig, type ServerConfigShape } from "./config";
import { realpathNearestExisting } from "./realpathNearestExisting";
import { isGroupContainerKind } from "@saint/shared/projectContainers";
import { PROJECT_FOLDERS_WORKTREE_ISSUE } from "@saint/shared/projectFolders";
import { workspaceRootsEqual } from "@saint/shared/threadWorkspace";
import { WORKSPACE_FILE_WRITE_CONFLICT_CODE } from "@saint/shared/workspaceFileWrite";
import {
  mergeProviderStartOptions,
  providerStartOptionsFromInstance,
  resolveModelSelectionInstanceId,
  resolveProviderInstance,
} from "@saint/shared/providerInstances";
import {
  isThreadDetailEventFor,
  THREAD_DETAIL_EVENT_TYPES,
} from "@saint/shared/threadDetailEvents";
import { listStudioThreadOutputs } from "./studioOutputs";
import {
  ensureStudioWorkspaceInstructionsFiles,
  STUDIO_WORKSPACE_SUBDIRECTORIES,
} from "./studioWorkspaceScaffold";
import { ensureGroupWorkspaceInstructionsFiles } from "./groupWorkspaceScaffold";
import { DevServerManager, findProjectDevServerForLocalServer } from "./devServerManager";
import { DeviceService } from "./device/Services/DeviceService";
import { makeWsDeviceHandlers } from "./device/wsDeviceHandlers";
import { makeDeviceFrameRouteLayer } from "./device/deviceFrameRoute";
import { ComputerService } from "./computer/Services/ComputerService";
import { makeWsComputerHandlers } from "./computer/wsComputerHandlers";
import { makeComputerFrameRouteLayer } from "./computer/computerFrameRoute";
import { ComputerEventInterests } from "./computer/computerEventInterests";
import { GitCore } from "./git/Services/GitCore";
import { GitHubCli } from "./git/Services/GitHubCli";
import { GitManager } from "./git/Services/GitManager";
import { GitHubCliError } from "./git/Errors";
import { GitStatusBroadcaster } from "./git/Services/GitStatusBroadcaster";
import { TextGeneration } from "./git/Services/TextGeneration";
import {
  beginGitHandoff,
  completeGitHandoff,
  discardPendingGitHandoff,
  gitHandoffMetadataCommand,
  recordGitHandoffResult,
} from "./gitHandoffOperations";
import { DEFAULT_RESOLVED_KEYBINDINGS, Keybindings } from "./keybindings";
import { createHtmlPreviewGrant } from "./htmlPreviewFiles";
import { createLocalPreviewGrant } from "./localImageFiles";
import { listLocalServers, stopLocalServer } from "./localServerMonitor";
import {
  archivedWorktreeHasNoOtherOwners,
  discardEmptyManagedWorktreeParent,
  discardManagedWorktreeResidue,
  isManagedWorktreePathCanonical,
  listManagedWorktrees,
  managedWorktreeSnapshotsDir,
  pruneProjectedArchivedManagedWorktrees,
} from "./managedWorktrees";
import {
  attachmentPrincipalForSession,
  CurrentManagedAttachmentPrincipal,
  LOCAL_LOOPBACK_ATTACHMENT_PRINCIPAL,
} from "./managedAttachmentPrincipal";
import { Open, resolveAvailableEditors } from "./open";
import {
  OrchestrationCommandInvariantError,
  OrchestrationCommandPreviouslyRejectedError,
  ProviderDeliveryRecoveryError,
} from "./orchestration/Errors";
import { makeDispatchCommandNormalizer } from "./orchestration/dispatchCommandNormalization";
import { sanitizeOrchestrationEventProviderOptions } from "./orchestration/providerOptionsSecurity";
import { prepareQuitResume } from "./orchestration/quitResume";
import { makeImportThreadHandler } from "./orchestration/importThreadRoute";
import { makeProjectImportHandlers } from "./orchestration/projectImportRoute";
import { makeProjectImportRepository } from "./persistence/projectImportRepository";
import { OrchestrationEngineService } from "./orchestration/Services/OrchestrationEngine";
import { ProviderCommandReactor } from "./orchestration/Services/ProviderCommandReactor";
import { SidechatExpiryReactor } from "./orchestration/Services/SidechatExpiryReactor";
import { ProjectionStateIncompleteError } from "./persistence/Errors";
import { ProjectionSnapshotQuery } from "./orchestration/Services/ProjectionSnapshotQuery";
import { shouldPublishThreadShellForEvent } from "./orchestration/threadShellEvents";
import { ProviderDiscoveryService } from "./provider/Services/ProviderDiscoveryService";
import { discoverSkillsCatalog, saintSkillsDir } from "./provider/skillsCatalog";
import { recoverUnregisteredGitHubCheckout } from "./project/githubProjectRegistration";
import { ProviderAdapterRegistry } from "./provider/Services/ProviderAdapterRegistry";
import { ProviderHealth } from "./provider/Services/ProviderHealth";
import { ProviderService } from "./provider/Services/ProviderService";
import { consumeCodexResetCreditEffect, listProviderUsage } from "./providerUsage";
import { getProviderUsageSnapshot } from "./providerUsageSnapshot";
import { ProfileStatsQuery } from "./profileStats";
import { ProviderContributionsQuery } from "./providerContributions";
import { RecapStatsQuery } from "./recapStats";
import { ThreadSearchQuery } from "./threadSearch";
import { redactSensitiveProcessArgs } from "./processArgumentRedaction";
import { ServerEnvironment } from "./environment/Services/ServerEnvironment";
import { ExternalMcpService } from "./externalMcp/Services/ExternalMcpService";
import { type McpConnectorError, McpConnectors } from "./mcpConnectors/Services/McpConnectors";
import { ServerLifecycleEvents } from "./serverLifecycleEvents";
import { ServerRuntimeStartup } from "./serverRuntimeStartup";
import { KeepAwakeService } from "./keepAwake";
import { ServerSettingsService } from "./serverSettings";
import { ProviderSessionDirectory } from "./provider/Services/ProviderSessionDirectory";
import { resolveProviderTranscriptPath } from "./provider/providerTranscripts";
import { isLoopbackHost } from "./startupAccess";
import { TerminalManager } from "./terminal/Services/Manager";
import { TerminalThreadTitleTracker } from "./terminal/terminalThreadTitleTracker";
import { resolveOutOfRootFileReference } from "./workspace/outOfRootFileReference";
import { projectWorkspaceChangeStreamKey } from "@saint/shared/workspaceWatchKey";
import { clearWorkspaceIndexCache } from "./workspaceEntries";
import { watchWorkspaceDirectories, watchWorkspaceFile } from "./workspaceFileChanges";
import { WorkspaceEntries } from "./workspace/Services/WorkspaceEntries";
import {
  WorkspaceFileConflictError,
  WorkspaceFileDeletedError,
  WorkspaceFileSystem,
  WorkspaceFileSystemError,
} from "./workspace/Services/WorkspaceFileSystem";
import {
  MAX_STREAMS_PER_RPC_CLIENT,
  MAX_THREAD_STREAMS_PER_RPC_CLIENT,
  makeWsStreamAdmission,
} from "./wsStreamAdmission";
import { ThreadDiagnosticsQuery } from "./diagnostics/Services/ThreadDiagnosticsQuery";
import { makeOwnerThreadDiagnosticReader } from "./diagnostics/ownerThreadDiagnostics";
import { OrchestrationEventStore } from "./persistence/Services/OrchestrationEventStore";
import { ProviderRuntimeEventRepository } from "./persistence/Services/ProviderRuntimeEvents";
import { requireWsOwnerSession } from "./wsOwnerAuthorization";
import { makeWsRequestAdmission } from "./wsRequestAdmission";
import { voiceUploadAdmissionGate } from "./voiceUploadAdmission";
import {
  provideWsConnectionSession,
  WS_CONNECTION_SESSION_HEADER,
  WsConnectionSessions,
  WsConnectionSessionsLive,
  type WsConnectionSession,
} from "./wsConnectionSessions";
import { guardClientPaths } from "./clientPathAccess";
import type { GitLabAuthEvent } from "@saint/contracts";
import { clientScopeFromUpgrade, CurrentClientScope } from "./clientScope";
import {
  defaultGitLabLoginSessionStore,
  getActiveGitLabLoginEnv,
  getActiveGitLabShimEnv,
} from "./git/GitLabLoginSessionService";
import { resolveScratchWorkspacesRoot } from "./scratchWorkspaces";
import {
  clientMayRunCommand,
  projectOwner,
  makeClientEventFilter,
  scopeSnapshotToClient,
  threadOwner,
} from "./orchestration/clientOwnership";
import {
  negotiateWsCompatibility,
  parseWsNegotiateSearchParams,
  validateWsFeatureCompatibility,
} from "./wsCompatibility";
import {
  isTrustedAppOrigin,
  normalizeCorsOrigin,
  requiresWebSocketAuthentication,
  shouldRejectUntrustedRequestOrigin,
} from "./trustedOrigins";
import { bufferLiveUiStream, type LiveUiStreamDropReport } from "./wsStreamBackpressure";
import {
  makeCursorSafeSnapshotLiveStream,
  makeResnapshotEscalationTracker,
} from "./wsSnapshotLiveStream";
import { PullRequestService } from "./pullRequests/Services/PullRequestService";
import { PullRequestAutoFixService } from "./pullRequestAutoFix/Services/PullRequestAutoFixService";
import { handleFlowRpc } from "./flow/flowRpc";
import { FlowService } from "./flow/Services/FlowService";
import { Ledger } from "./ledger/Services/Ledger";
import { SapBus } from "./sap/Services/SapBus";
import { CyberSecurity } from "./cyberSecurity/Services/CyberSecurity";
import { Economy, EconomyError } from "./economy/Services/Economy";
import {
  GitHubInboxRateLimitedError,
  GitHubInboxService,
} from "./githubInbox/Services/GitHubInboxService";
import { resolveGitHubRepository } from "./pullRequests/repositoryResolution";
import {
  GitHubProjectProvisioningError,
  makeGitHubProjectProvisioner,
} from "./project/githubProjectProvisioning";

export function canManageExternalMcp(role: "owner" | "client"): boolean {
  return role === "owner";
}

const MAX_DIAGNOSTIC_CHILD_PROCESSES = 80;
const MAX_DIAGNOSTIC_ARGS_CHARS = 500;

// Bounded window a thread subscription waits for the projector to commit the
// thread's detail read model before failing with THREAD_SNAPSHOT_NOT_FOUND.
// Covers subscribe-vs-projection races on freshly created threads; a thread
// that truly does not exist still fails, just this much later.
const THREAD_DETAIL_SNAPSHOT_BOOTSTRAP_TIMEOUT_MS = 5_000;
const THREAD_DETAIL_SNAPSHOT_BOOTSTRAP_POLL_MS = 100;

class WsRequestAdmissionMiddleware extends RpcMiddleware.Service<WsRequestAdmissionMiddleware>()(
  "saint/WsRequestAdmissionMiddleware",
  { error: WsRpcError, requiredForClient: false },
) {}

// Optional device, computer, and project-agent link groups are served on the
// same socket: one connection, one admission middleware, one exhaustive
// handler map.
const AdmittedWsFeatureRpcGroup = WsFeatureRpcGroup.merge(WsDeviceRpcGroup)
  .merge(WsComputerRpcGroup)
  .merge(WsProjectAgentRpcGroup)
  .merge(WsAutomationTodoRpcGroup)
  .merge(WsUiSyncRpcGroup)
  .merge(WsHyperAgentRpcGroup)
  .middleware(WsRequestAdmissionMiddleware);

const wsRequestAdmissionMiddlewareLayer = Layer.effect(
  WsRequestAdmissionMiddleware,
  Effect.gen(function* () {
    const admission = yield* makeWsRequestAdmission;
    const connectionSessions = yield* WsConnectionSessions;
    return ((effect, options) => {
      // Handler fibers descend from the RPC server fiber (forked at layer build),
      // not from the connection's HTTP upgrade fiber, so connection-scoped
      // services must be re-provided here from the connection-session registry.
      const scoped = provideWsConnectionSession(
        effect,
        connectionSessions.lookup(Headers.get(options.headers, WS_CONNECTION_SESSION_HEADER)),
      );
      return RpcSchema.isStreamSchema(options.rpc.successSchema)
        ? scoped
        : admission.guard(options.clientId, options.rpc._tag, scoped);
    }) satisfies RpcMiddleware.RpcMiddleware<never, WsRpcError, never>;
  }),
);

// Relative subdirectories scaffolded under a freshly created chat container workspace root.
// The Studio layout lives in studioWorkspaceScaffold.ts alongside its instruction files.
const CHAT_WORKSPACE_SUBDIRECTORIES = ["work", "outputs"] as const;

interface ProcessTableRow {
  readonly pid: number;
  readonly ppid: number;
  readonly rssBytes: number;
  readonly virtualSizeBytes: number;
  readonly command: string;
  readonly args: string;
}

function redactAndTruncateProcessArgs(args: string): string {
  const redacted = redactSensitiveProcessArgs(args, {
    truncateSensitiveEnvironmentRemainder: true,
  });
  return redacted.length > MAX_DIAGNOSTIC_ARGS_CHARS
    ? `${redacted.slice(0, Math.max(0, MAX_DIAGNOSTIC_ARGS_CHARS - 15))}... [truncated]`
    : redacted;
}

function parseProcessTable(output: string): ProcessTableRow[] {
  const rows: ProcessTableRow[] = [];
  for (const line of output.split(/\r?\n/)) {
    const match = line.trim().match(/^(\d+)\s+(\d+)\s+(\d+)\s+(\d+)\s+(\S+)(?:\s+(.*))?$/);
    if (!match) {
      continue;
    }
    rows.push({
      pid: Number(match[1]),
      ppid: Number(match[2]),
      rssBytes: Number(match[3]) * 1024,
      virtualSizeBytes: Number(match[4]) * 1024,
      command: match[5] ?? "",
      args: redactAndTruncateProcessArgs(match[6] ?? ""),
    });
  }
  return rows;
}

function collectDescendantProcesses(
  rows: readonly ProcessTableRow[],
  rootPid: number,
): ProcessTableRow[] {
  const childrenByParent = new Map<number, ProcessTableRow[]>();
  for (const row of rows) {
    const children = childrenByParent.get(row.ppid) ?? [];
    children.push(row);
    childrenByParent.set(row.ppid, children);
  }

  const descendants: ProcessTableRow[] = [];
  const stack = [...(childrenByParent.get(rootPid) ?? [])];
  while (stack.length > 0) {
    const row = stack.pop()!;
    descendants.push(row);
    stack.push(...(childrenByParent.get(row.pid) ?? []));
  }
  return descendants.toSorted((left, right) => right.rssBytes - left.rssBytes);
}

function readDescendantProcesses(rootPid: number): Promise<ProcessTableRow[]> {
  if (process.platform === "win32") {
    return Promise.resolve([]);
  }
  return new Promise((resolve) => {
    execFile(
      "ps",
      ["-axo", "pid=,ppid=,rss=,vsz=,comm=,args="],
      { maxBuffer: 2 * 1024 * 1024 },
      (_error, stdout) => {
        resolve(collectDescendantProcesses(parseProcessTable(stdout), rootPid));
      },
    );
  });
}

// Explorer entry errors reach a toast: show the detail ("a.txt already exists.")
// rather than the operation-and-root prefix of the error's own message.
function explorerEntryRpcError(cause: unknown, fallbackMessage: string) {
  return cause instanceof WorkspaceFileSystemError
    ? new WsRpcError({ message: cause.detail, retryable: false })
    : toWsRpcError(cause, fallbackMessage);
}

export function toWsRpcError(cause: unknown, fallbackMessage: string) {
  if (Schema.is(WsRpcError)(cause)) {
    return cause;
  }
  if (cause instanceof ProviderDeliveryRecoveryError) {
    return new WsRpcError({
      message: cause.message,
      code:
        cause.reason === "stop-required"
          ? "PROVIDER_DELIVERY_STOP_REQUIRED"
          : "PROVIDER_DELIVERY_STOP_UNCONFIRMED",
      retryable: false,
      cause,
    });
  }
  if (
    cause instanceof OrchestrationCommandInvariantError ||
    cause instanceof OrchestrationCommandPreviouslyRejectedError
  ) {
    return new WsRpcError({
      message: cause.message,
      code: "ORCHESTRATION_COMMAND_REJECTED",
      retryable: false,
      cause,
    });
  }
  // Missing projector cursors make the snapshot fence underivable. Mark the
  // failure non-retryable with its own code so clients surface a diagnosable
  // fault instead of restarting the stream into the same condition forever.
  if (Schema.is(ProjectionStateIncompleteError)(cause)) {
    return new WsRpcError({
      message: cause.message,
      code: "ORCHESTRATION_PROJECTION_STATE_INCOMPLETE",
      retryable: false,
      cause,
    });
  }
  return new WsRpcError({
    message: cause instanceof Error && cause.message.length > 0 ? cause.message : fallbackMessage,
    cause,
  });
}

// Process-wide so a subscriber's restart chain survives its own reconnects
// (the client id is stable across a socket reconnect), but keyed per
// subscriber inside the tracker — see makeResnapshotEscalationTracker.
const resnapshotEscalationTracker = makeResnapshotEscalationTracker();

// Legacy/native callers may pin a text-generation model via the model-only
// `textGenerationModel` field. Downstream routing prefers a model selection
// over the raw model, so the global settings selection must only be injected
// when the caller supplied neither — injecting it alongside an explicit model
// would silently reroute the request to the globally configured model.
function resolveTextGenerationRouting(
  settings: ServerSettings,
  input: {
    readonly textGenerationModel?: string | undefined;
    readonly textGenerationModelSelection?: ModelSelection | undefined;
    readonly providerOptions?: ProviderStartOptions | undefined;
  },
): {
  readonly model: string;
  readonly modelSelection: ModelSelection | undefined;
  readonly providerOptions: ProviderStartOptions | undefined;
} {
  const explicitModel = input.textGenerationModel?.trim();
  if (!input.textGenerationModelSelection && explicitModel) {
    return {
      model: explicitModel,
      modelSelection: undefined,
      providerOptions: input.providerOptions,
    };
  }
  const modelSelection =
    input.textGenerationModelSelection ?? settings.textGenerationModelSelection;
  const instance = resolveProviderInstance(settings, {
    provider: modelSelection.provider,
    instanceId: resolveModelSelectionInstanceId(modelSelection),
  });
  return {
    model: explicitModel || modelSelection.model,
    modelSelection,
    providerOptions: mergeProviderStartOptions(
      input.providerOptions,
      instance ? providerStartOptionsFromInstance(instance) : undefined,
    ),
  };
}

const failLiveUiStreamForSnapshotResync = (report: LiveUiStreamDropReport) =>
  Effect.fail(
    new WsRpcError({
      message: `${report.message}; restarting stream to refresh snapshot.`,
    }),
  );

// Must mirror the cases of toShellStreamEvent: events rejected here are dropped
// before the live-UI buffer so the sliding window only holds events that can
// actually project to a shell update.
function isShellRelevantEvent(event: OrchestrationEvent): boolean {
  return (
    event.type === "space.created" ||
    event.type === "space.meta-updated" ||
    event.type === "space.order-updated" ||
    event.type === "space.deleted" ||
    event.type === "project.created" ||
    event.type === "project.meta-updated" ||
    event.type === "project.deleted" ||
    event.type === "thread.deleted" ||
    (event.aggregateKind === "thread" && shouldPublishThreadShellForEvent(event))
  );
}

/** Keeps the two worktree RPCs behind the same project eligibility check. */
export function makeProjectWorktreeGuard<E1, R1, E2, R2>(dependencies: {
  readonly canonicalizeWorkspaceRoot: (cwd: string) => Effect.Effect<string, E1, R1>;
  readonly getActiveProjectByWorkspaceRoot: (
    cwd: string,
  ) => Effect.Effect<Option.Option<OrchestrationProject>, E2, R2>;
}) {
  return (cwd: string) =>
    dependencies.canonicalizeWorkspaceRoot(cwd).pipe(
      Effect.flatMap(dependencies.getActiveProjectByWorkspaceRoot),
      Effect.flatMap((project) =>
        Option.isSome(project) && (project.value.additionalFolders ?? []).length > 0
          ? Effect.fail(new WsRpcError({ message: PROJECT_FOLDERS_WORKTREE_ISSUE }))
          : Effect.void,
      ),
    );
}

const makeWsRpcHandlersLayer = () =>
  AdmittedWsFeatureRpcGroup.toLayer(
    Effect.gen(function* () {
      const checkpointDiffQuery = yield* CheckpointDiffQuery;
      const automationService = yield* AutomationService;
      const todoService = yield* TodoService;
      const providedUiSync = Option.getOrUndefined(yield* Effect.serviceOption(UiSyncService));
      const uiSyncService = providedUiSync ?? (yield* makeInMemoryUiSyncService());
      const presenceClientIdByConnectionKey = new Map<string, string>();
      const projectAgentService = yield* ProjectAgentService;
      const projectAgentRepository = yield* ProjectAgentRepository;
      const config = yield* ServerConfig;
      const providedEditorLanguage = Option.getOrUndefined(
        yield* Effect.serviceOption(EditorLanguage),
      );
      const providedEditorDebug = Option.getOrUndefined(yield* Effect.serviceOption(EditorDebug));
      const editorLanguages = providedEditorLanguage ?? new EditorLanguageService();
      const editorDebug = providedEditorDebug ?? new EditorDebugService(config.stateDir);
      if (!providedEditorDebug) {
        yield* Effect.addFinalizer(() => Effect.promise(() => editorDebug.dispose()));
      }
      if (!providedEditorLanguage) {
        yield* Effect.addFinalizer(() => Effect.sync(() => editorLanguages.dispose()));
      }
      const devServerManager = yield* DevServerManager;
      const fileSystem = yield* FileSystem.FileSystem;
      const externalMcp = yield* ExternalMcpService;
      const mcpConnectors = yield* McpConnectors;
      const git = yield* GitCore;
      const github = yield* GitHubCli;
      const gitManager = yield* GitManager;
      const gitStatusBroadcaster = yield* GitStatusBroadcaster;
      const keybindings = yield* Keybindings;
      const open = yield* Open;
      const orchestrationEngine = yield* OrchestrationEngineService;
      const providerCommandReactor = yield* ProviderCommandReactor;
      const sidechatExpiryReactor = yield* SidechatExpiryReactor;
      const path = yield* Path.Path;
      const pullRequests = yield* PullRequestService;
      const pullRequestAutoFix = yield* PullRequestAutoFixService;
      const flowRpc = handleFlowRpc({ flows: yield* FlowService, ledger: yield* Ledger });
      const sapBus = yield* SapBus;
      const cyberSecurity = yield* CyberSecurity;
      const economyService = Option.getOrUndefined(yield* Effect.serviceOption(Economy));
      const economy = <A>(
        run: (service: typeof Economy.Service) => Effect.Effect<A, EconomyError>,
      ) =>
        economyService
          ? run(economyService)
          : Effect.fail(
              new EconomyError({ message: "Host economy is not running on this server." }),
            );
      const githubInbox = yield* GitHubInboxService;
      const profileStatsQuery = yield* ProfileStatsQuery;
      const recapStatsQuery = yield* RecapStatsQuery;
      const providerContributionsQuery = yield* ProviderContributionsQuery;
      const threadSearchQuery = yield* ThreadSearchQuery;
      const projectionReadModelQuery = yield* ProjectionSnapshotQuery;
      const providerAdapterRegistry = yield* ProviderAdapterRegistry;
      const providerDiscoveryService = yield* ProviderDiscoveryService;
      const providerHealth = yield* ProviderHealth;
      const providerService = yield* ProviderService;
      const lifecycleEvents = yield* ServerLifecycleEvents;
      const runtimeStartup = yield* ServerRuntimeStartup;
      const serverEnvironment = yield* ServerEnvironment;
      const serverSettings = yield* ServerSettingsService;
      const keepAwake = yield* KeepAwakeService;
      const terminalManager = yield* TerminalManager;
      const textGeneration = yield* TextGeneration;
      const workspaceEntries = yield* WorkspaceEntries;
      const workspaceFileSystem = yield* WorkspaceFileSystem;
      const threadDiagnostics = yield* ThreadDiagnosticsQuery;
      const eventStore = yield* OrchestrationEventStore;
      const providerRuntimeEvents = yield* ProviderRuntimeEventRepository;
      const providerSessionDirectory = yield* ProviderSessionDirectory;
      const readOwnerThreadDiagnostics = makeOwnerThreadDiagnosticReader({
        eventStore,
        providerRuntimeEvents,
        requireThreadShell: (threadId) =>
          projectionReadModelQuery.getThreadShellById(ThreadId.makeUnsafe(threadId)).pipe(
            Effect.flatMap(
              Option.match({
                onNone: () => Effect.fail(new Error("Thread was not found.")),
                onSome: Effect.succeed,
              }),
            ),
          ),
      });
      // Optional so route-level tests and non-macOS builds can mount the RPC
      // group without a device engine; the handlers below then refuse cleanly
      // with the same unsupported-platform answer the backend would give.
      const deviceService = Option.getOrUndefined(yield* Effect.serviceOption(DeviceService));
      const computerService = Option.getOrUndefined(yield* Effect.serviceOption(ComputerService));
      const connectionSessions = yield* WsConnectionSessions;
      const computerInterests = new ComputerEventInterests(connectionSessions.onClose);
      const computerHandlers = makeWsComputerHandlers(
        computerService,
        Option.getOrUndefined(yield* Effect.serviceOption(AgentGatewaySessionRegistry)),
      );
      const runGitAction = yield* makeGitActionRunner((input, publish) =>
        Effect.gen(function* () {
          const settings = yield* serverSettings.getSettings;
          const routing = resolveTextGenerationRouting(settings, input);
          yield* gitManager.runStackedAction(
            {
              ...input,
              ...(routing.modelSelection
                ? { textGenerationModelSelection: routing.modelSelection }
                : {}),
              ...(routing.providerOptions ? { providerOptions: routing.providerOptions } : {}),
            },
            { actionId: input.actionId, progressReporter: { publish } },
          );
          yield* refreshGitStatusInBackground(input.cwd);
        }).pipe(
          Effect.catchCause((cause) => Effect.fail(toWsRpcError(cause, "Git action failed"))),
        ),
      );
      const githubProjectProvisioner = yield* makeGitHubProjectProvisioner({
        homeDir: config.homeDir,
        fileSystem,
        path,
        git,
        github,
      });
      const streamAdmission = yield* makeWsStreamAdmission({
        recordRejection: (incident) =>
          threadDiagnostics
            .recordOperationalDiagnostic({
              ...(incident.threadId ? { threadId: incident.threadId } : {}),
              source: "server",
              kind: "ws.stream-admission-rejected",
              severity: "warning",
              code: incident.errorCode,
              detail: {
                reason: incident.reason,
                active: incident.active,
                activeThreads: incident.activeThreads,
                streamLimit: MAX_STREAMS_PER_RPC_CLIENT,
                threadLimit: MAX_THREAD_STREAMS_PER_RPC_CLIENT,
              },
              occurredAt: new Date().toISOString(),
            })
            .pipe(
              Effect.catch((error) =>
                Effect.logWarning("Failed to persist streaming RPC rejection diagnostic.", {
                  error: String(error),
                }),
              ),
            ),
      });
      const trackSidechatVisibility =
        (threadId: ThreadId) =>
        <A, E, R>(stream: Stream.Stream<A, E, R>): Stream.Stream<A, E, R> =>
          Stream.unwrap(
            Effect.acquireRelease(sidechatExpiryReactor.viewStarted(threadId), () =>
              sidechatExpiryReactor.viewEnded(threadId),
            ).pipe(Effect.as(stream)),
          );
      const recordThreadStreamOverflow = (threadId: string, report: LiveUiStreamDropReport) =>
        threadDiagnostics
          .recordOperationalDiagnostic({
            threadId,
            source: "server",
            kind: "ws.thread-stream-overflow",
            severity: "warning",
            code: ORCHESTRATION_STREAM_OVERFLOW_CODE,
            detail: {
              label: report.label,
              capacity: report.capacity,
              retainedSerializedBytes: report.retainedSerializedBytes ?? null,
              maxSerializedBytes: report.maxSerializedBytes ?? null,
              retryable: true,
            },
            occurredAt: new Date().toISOString(),
          })
          .pipe(
            Effect.catch((error) =>
              Effect.logWarning("Failed to persist thread stream overflow diagnostic.", {
                error: String(error),
              }),
            ),
          );
      const recordThreadResnapshotRequired = (
        threadId: string,
        report: {
          readonly snapshotSequence: number;
          readonly highWaterSequence: number;
          readonly replayCount: number;
          readonly replayLimit: number;
        },
      ) =>
        threadDiagnostics
          .recordOperationalDiagnostic({
            threadId,
            source: "server",
            kind: "ws.thread-stream-resnapshot-required",
            severity: "warning",
            code: "ORCHESTRATION_RESNAPSHOT_REQUIRED",
            detail: {
              snapshotSequence: report.snapshotSequence,
              highWaterSequence: report.highWaterSequence,
              replayCount: report.replayCount,
              replayLimit: report.replayLimit,
            },
            occurredAt: new Date().toISOString(),
          })
          .pipe(
            Effect.catch((error) =>
              Effect.logWarning("Failed to persist thread resnapshot diagnostic.", {
                error: String(error),
              }),
            ),
          );

      // A thread subscription can race the projector: the client subscribes the
      // moment a create/turn RPC resolves, while the detail read model commits
      // asynchronously behind the journal. Failing straight away with
      // THREAD_SNAPSHOT_NOT_FOUND tears the stream down for a thread the server
      // is actively running. Waiting here is safe because the cursor-safe
      // stream attaches its live tap before evaluating the snapshot effect, so
      // no event that commits during the wait is lost.
      const loadThreadDetailSnapshotWithBootstrapWait = (threadId: ThreadId) =>
        Effect.gen(function* () {
          const deadline = Date.now() + THREAD_DETAIL_SNAPSHOT_BOOTSTRAP_TIMEOUT_MS;
          while (true) {
            const detail = yield* projectionReadModelQuery.getThreadDetailSnapshotById(threadId);
            if (Option.isSome(detail) || Date.now() >= deadline) {
              return detail;
            }
            yield* Effect.sleep(THREAD_DETAIL_SNAPSHOT_BOOTSTRAP_POLL_MS);
          }
        });

      const isGlobalGitHubCliError = (error: unknown): error is GitHubCliError =>
        error instanceof GitHubCliError &&
        (error.reason === "not-installed" || error.reason === "not-authenticated");

      const toPullRequestsRpcError = (cause: unknown, fallbackMessage: string) => {
        if (isGlobalGitHubCliError(cause)) {
          return new PullRequestsUnavailableError({
            reason: cause.reason === "not-installed" ? "gh-not-installed" : "gh-not-authenticated",
            message: cause.detail,
          });
        }
        if (cause instanceof GitHubInboxRateLimitedError) {
          return new PullRequestsUnavailableError({
            reason: "rate-limited",
            message: cause.message,
            retryAt: cause.retryAt,
          });
        }
        if (cause instanceof GitHubCliError && cause.reason === "rate-limited") {
          return new PullRequestsUnavailableError({
            reason: "rate-limited",
            message: cause.detail,
          });
        }
        return toWsRpcError(cause, fallbackMessage);
      };

      const pullRequestsEffect = <A, E, R>(
        effect: Effect.Effect<A, E, R>,
        fallbackMessage: string,
      ) => effect.pipe(Effect.mapError((cause) => toPullRequestsRpcError(cause, fallbackMessage)));
      const canonicalizeProjectWorkspaceRoot = Effect.fnUntraced(function* (
        workspaceRoot: string,
        options: { readonly createIfMissing?: boolean } = {},
      ) {
        const rawWorkspaceRoot = workspaceRoot.trim();
        const expandedWorkspaceRoot =
          rawWorkspaceRoot === "~"
            ? config.homeDir
            : rawWorkspaceRoot.startsWith("~/") || rawWorkspaceRoot.startsWith("~\\")
              ? path.join(config.homeDir, rawWorkspaceRoot.slice(2))
              : rawWorkspaceRoot;
        const normalizedWorkspaceRoot = path.resolve(expandedWorkspaceRoot);
        let workspaceStat = yield* fileSystem
          .stat(normalizedWorkspaceRoot)
          .pipe(Effect.catch(() => Effect.succeed(null)));
        if (!workspaceStat) {
          if (!options.createIfMissing) {
            return yield* new WsRpcError({
              message: `Project directory does not exist: ${normalizedWorkspaceRoot}`,
            });
          }
          yield* fileSystem.makeDirectory(normalizedWorkspaceRoot, { recursive: true }).pipe(
            Effect.mapError(
              (cause) =>
                new WsRpcError({
                  message: `Failed to create project directory: ${normalizedWorkspaceRoot}`,
                  cause,
                }),
            ),
          );
          workspaceStat = yield* fileSystem
            .stat(normalizedWorkspaceRoot)
            .pipe(Effect.catch(() => Effect.succeed(null)));
          if (!workspaceStat) {
            return yield* new WsRpcError({
              message: `Failed to create project directory: ${normalizedWorkspaceRoot}`,
            });
          }
        }
        if (workspaceStat.type !== "Directory") {
          return yield* new WsRpcError({
            message: `Project path is not a directory: ${normalizedWorkspaceRoot}`,
          });
        }
        return yield* realpathNearestExisting(normalizedWorkspaceRoot).pipe(
          Effect.provideService(FileSystem.FileSystem, fileSystem),
          Effect.provideService(Path.Path, path),
        );
      });
      // Fail before Git runs; a refused turn must not leave an orphaned worktree.
      const refuseMultiFolderProjectWorktree = makeProjectWorktreeGuard({
        canonicalizeWorkspaceRoot: canonicalizeProjectWorkspaceRoot,
        getActiveProjectByWorkspaceRoot: projectionReadModelQuery.getActiveProjectByWorkspaceRoot,
      });
      // One mkdir loop shared by every container kind; the relative directory set is the
      // only thing that varies (general chats scaffold work/outputs, Studio mirrors the
      // Claude Outbox layout). Keeping a single implementation keeps error handling and
      // idempotency identical across kinds.
      const prepareWorkspaceSubdirectories = Effect.fnUntraced(function* (
        workspaceRoot: string,
        relativeDirnames: readonly string[],
      ) {
        for (const dirname of relativeDirnames) {
          const childPath = path.join(workspaceRoot, dirname);
          yield* fileSystem.makeDirectory(childPath, { recursive: true }).pipe(
            Effect.mapError(
              (cause) =>
                new WsRpcError({
                  message: `Failed to create workspace directory: ${childPath}`,
                  cause,
                }),
            ),
          );
        }
      });
      const prepareChatWorkspaceRoot = (workspaceRoot: string) =>
        prepareWorkspaceSubdirectories(workspaceRoot, CHAT_WORKSPACE_SUBDIRECTORIES);
      // Instruction files are best-effort: they steer agents toward the Outbox layout but
      // must never fail (or retry-loop) the container create that scaffolds the folders.
      const prepareStudioWorkspaceRoot = (workspaceRoot: string) =>
        prepareWorkspaceSubdirectories(workspaceRoot, STUDIO_WORKSPACE_SUBDIRECTORIES).pipe(
          Effect.andThen(
            ensureStudioWorkspaceInstructionsFiles(workspaceRoot).pipe(
              Effect.catch((cause) =>
                Effect.logWarning("failed to write studio workspace instructions", {
                  workspaceRoot,
                  cause,
                }),
              ),
              Effect.provideService(FileSystem.FileSystem, fileSystem),
              Effect.provideService(Path.Path, path),
            ),
          ),
        );
      const prepareGroupWorkspaceRoot = (workspaceRoot: string) =>
        fileSystem.makeDirectory(workspaceRoot, { recursive: true }).pipe(
          Effect.mapError(
            (cause) =>
              new WsRpcError({
                message: `Failed to create hub workspace: ${workspaceRoot}`,
                cause,
              }),
          ),
          Effect.andThen(
            ensureGroupWorkspaceInstructionsFiles(workspaceRoot).pipe(
              Effect.catch((cause) =>
                Effect.logWarning("failed to write hub workspace instructions", {
                  workspaceRoot,
                  cause,
                }),
              ),
              Effect.provideService(FileSystem.FileSystem, fileSystem),
              Effect.provideService(Path.Path, path),
            ),
          ),
        );

      const normalizeDispatchCommand = makeDispatchCommandNormalizer<WsRpcError>({
        attachmentsDir: config.attachmentsDir,
        chatWorkspaceRoot: config.chatWorkspaceRoot,
        studioWorkspaceRoot: config.studioWorkspaceRoot,
        groupsWorkspaceRoot: config.groupsWorkspaceRoot,
        fileSystem,
        path,
        canonicalizeProjectWorkspaceRoot,
        listGroupWorkspaceRoots: () =>
          projectionReadModelQuery.getCommandReadModel().pipe(
            Effect.map((readModel) =>
              readModel.projects
                .filter((project) => project.kind === "group" && project.deletedAt === null)
                .map((project) => ({
                  projectId: project.id,
                  workspaceRoot: project.workspaceRoot,
                })),
            ),
            Effect.mapError(
              (cause) =>
                new WsRpcError({
                  message: "Failed to list hub workspace roots.",
                  cause,
                }),
            ),
          ),
        prepareChatWorkspaceRoot,
        prepareStudioWorkspaceRoot,
        prepareGroupWorkspaceRoot,
      });

      const importThread = makeImportThreadHandler({
        fileSystem,
        orchestrationEngine,
        path,
        platform: process.platform,
        projectionSnapshotQuery: projectionReadModelQuery,
        providerAdapterRegistry,
        providerService,
        serverConfig: config,
        serverSettings,
      });
      const projectImports = makeProjectImportHandlers({
        repository: yield* makeProjectImportRepository,
        orchestrationEngine,
        providerService,
        providerAdapterRegistry,
        serverSettings,
        homeDir: config.homeDir,
        stateDir: config.stateDir,
      });

      const dispatchOrchestrationCommand = (command: OrchestrationCommand) =>
        Effect.gen(function* () {
          const attachmentPrincipal = yield* CurrentManagedAttachmentPrincipal;
          const clientScope = yield* CurrentClientScope;
          return yield* runtimeStartup.enqueueCommand(
            orchestrationEngine.dispatch(command, {
              attachmentPrincipal,
              clientScope,
              readLiveSteerTurn: (ownerThreadId) =>
                providerService
                  .listSessions()
                  .pipe(
                    Effect.map(
                      (sessions) =>
                        sessions.find(
                          (session) =>
                            session.threadId === ownerThreadId && session.status === "running",
                        )?.activeTurnId,
                    ),
                  ),
            }),
          );
        });

      // Per-desktop data partitioning (see clientScope.ts). A null scope is an unscoped server and
      // every helper below passes data through untouched.
      const clientVisibleThread = (threadId: ThreadId) =>
        Effect.gen(function* () {
          const scope = yield* CurrentClientScope;
          if (scope === null) return true;
          return threadOwner(yield* orchestrationEngine.getReadModel(), threadId) === scope;
        });
      const scopeSnapshot = <S extends Parameters<typeof scopeSnapshotToClient>[0]>(snapshot: S) =>
        Effect.map(CurrentClientScope.asEffect(), (scope) =>
          scope === null ? snapshot : scopeSnapshotToClient(snapshot, scope),
        );
      // Reads the read model only when the stream runs, after its live subscription is open, so
      // every creation is either in the seed or still ahead in the stream.
      const keepClientEvents = <E, R>(stream: Stream.Stream<OrchestrationEvent, E, R>) =>
        Stream.unwrap(
          Effect.gen(function* () {
            const scope = yield* CurrentClientScope;
            if (scope === null) return stream;
            const keep = makeClientEventFilter(yield* orchestrationEngine.getReadModel(), scope);
            return stream.pipe(Stream.filter(keep));
          }),
        );

      // What one client owns, read fresh each call (projects are created while streams run).
      const clientView = Effect.gen(function* () {
        const scope = yield* CurrentClientScope;
        if (scope === null) return null;
        const readModel = yield* orchestrationEngine.getReadModel();
        return {
          scope,
          projectOwnerOf: (projectId: string) => projectOwner(readModel, projectId as ProjectId),
          ownsProject: (projectId: string) =>
            projectOwner(readModel, projectId as ProjectId) === scope,
          threadOwnerOf: (threadId: string) => threadOwner(readModel, threadId as ThreadId),
          ownsThread: (threadId: string) => threadOwner(readModel, threadId as ThreadId) === scope,
        };
      });
      type ClientView = NonNullable<Effect.Success<typeof clientView>>;
      const deniedForClient = () =>
        new WsRpcError({ message: "That item does not belong to this computer." });
      /** Fails when the project exists but belongs to another client; unknown ids pass. */
      const requireClientProject = (projectId: string | null | undefined) =>
        Effect.flatMap(clientView, (view) => {
          if (view === null || projectId == null) return Effect.void;
          const owner = view.projectOwnerOf(projectId);
          return owner === undefined || owner === view.scope
            ? Effect.void
            : Effect.fail(deniedForClient());
        });
      /** Fails when the thread exists but belongs to another client; unknown ids pass. */
      const requireClientThread = (threadId: string | null | undefined) =>
        Effect.flatMap(clientView, (view) => {
          if (view === null || threadId == null) return Effect.void;
          const owner = view.threadOwnerOf(threadId);
          return owner === undefined || owner === view.scope
            ? Effect.void
            : Effect.fail(deniedForClient());
        });
      /** Hub (project agent) calls: the hub project, a linked project and a thread must be this client's. */
      const requireClientHub = (input: {
        readonly projectId: string;
        readonly linkedProjectId?: string | undefined;
        readonly threadId?: string | undefined;
      }) =>
        requireClientProject(input.projectId).pipe(
          Effect.andThen(requireClientProject(input.linkedProjectId)),
          Effect.andThen(requireClientThread(input.threadId)),
        );
      const requireClientCommand = (command: Parameters<typeof clientMayRunCommand>[1]) =>
        Effect.gen(function* () {
          const scope = yield* CurrentClientScope;
          if (
            scope !== null &&
            !clientMayRunCommand(scope, command, yield* orchestrationEngine.getReadModel())
          ) {
            return yield* Effect.fail(deniedForClient());
          }
        });
      // A draft chat's terminal opens before its thread exists, so the opener stands in as its
      // owner until the thread is created.
      // ponytail: entries live until restart (one short string per draft thread opened).
      const terminalOpeners = new Map<string, string>();
      const terminalOwnerFor = (view: ClientView, threadId: string) =>
        view.threadOwnerOf(threadId) ?? terminalOpeners.get(threadId);
      const requireClientTerminal = (threadId: string) =>
        Effect.flatMap(clientView, (view) => {
          if (view === null) return Effect.void;
          const owner = terminalOwnerFor(view, threadId);
          return owner === undefined || owner === view.scope
            ? Effect.void
            : Effect.fail(deniedForClient());
        });
      const rememberTerminalOpener = (threadId: string) =>
        Effect.map(clientView, (view) => {
          if (view !== null && view.threadOwnerOf(threadId) === undefined) {
            terminalOpeners.set(threadId, view.scope);
          }
        });
      /** Runs `transform` on each stream item for a scoped client (None drops it). */
      const scopeStream = <A, E, R>(
        stream: Stream.Stream<A, E, R>,
        transform: (view: ClientView, item: A) => Option.Option<A>,
      ) =>
        stream.pipe(
          Stream.mapEffect((item) =>
            Effect.map(clientView, (view) =>
              view === null ? Option.some(item) : transform(view, item),
            ),
          ),
          Stream.flatMap((item) =>
            Option.isSome(item) ? Stream.succeed(item.value) : Stream.empty,
          ),
        );
      const scopedList = <A>(
        items: ReadonlyArray<A>,
        projectIdOf: (item: A) => string | null | undefined,
      ) =>
        Effect.map(clientView, (view) =>
          view === null
            ? items
            : items.filter((item) => {
                const id = projectIdOf(item);
                return id != null && view.ownsProject(id);
              }),
        );
      const flowProjectId = (flowId: string) =>
        flowRpc
          .list({})
          .pipe(Effect.map(({ runs }) => runs.find((run) => run.id === flowId)?.projectId));
      const automationProjectId = (automationId: string) =>
        automationService
          .list({})
          .pipe(
            Effect.map(
              ({ definitions }) => definitions.find((d) => d.id === automationId)?.projectId,
            ),
          );
      const automationRunProjectId = (runId: string) =>
        automationService
          .list({})
          .pipe(Effect.map(({ runs }) => runs.find((run) => run.id === runId)?.projectId));
      const requireOwnFlow = (flowId: string) =>
        flowProjectId(flowId).pipe(Effect.flatMap(requireClientProject));
      const refuseSharedForClient = Effect.flatMap(clientView, (view) =>
        view === null
          ? Effect.void
          : Effect.fail(
              new WsRpcError({ message: "This is only available to the server's owner." }),
            ),
      );
      const requireOwnAutomation = (automationId: string) =>
        automationProjectId(automationId).pipe(Effect.flatMap(requireClientProject));
      const requireOwnAutomationRun = (runId: string) =>
        automationRunProjectId(runId).pipe(Effect.flatMap(requireClientProject));
      const automationsForClient = (view: ClientView, result: AutomationListResult) => {
        const definitions = result.definitions.filter((d) => view.ownsProject(d.projectId));
        const ids = new Set<string>(definitions.map((d) => d.id));
        return {
          definitions,
          runs: result.runs.filter((run) => view.ownsProject(run.projectId)),
          memories: (result.memories ?? []).filter((m) => ids.has(m.automationId)),
        };
      };
      const scopeAutomationList = (result: AutomationListResult) =>
        Effect.map(clientView, (view) =>
          view === null ? result : { ...result, ...automationsForClient(view, result) },
        );
      // Deletes carry only an id, so each subscription remembers which ids it has shown.
      const scopeAutomationEvents = <E, R>(stream: Stream.Stream<AutomationStreamEvent, E, R>) =>
        Stream.suspend(() => {
          const shown = new Set<string>();
          return scopeStream(stream, (view, event): Option.Option<AutomationStreamEvent> => {
            switch (event.type) {
              case "snapshot": {
                const scoped = automationsForClient(view, event);
                shown.clear();
                for (const d of scoped.definitions) shown.add(d.id);
                return Option.some({ ...event, ...scoped });
              }
              case "definition-upserted":
                if (view.ownsProject(event.definition.projectId)) {
                  shown.add(event.definition.id);
                  return Option.some(event);
                }
                return shown.delete(event.definition.id)
                  ? Option.some({ type: "definition-deleted", automationId: event.definition.id })
                  : Option.none();
              case "definition-deleted":
                return shown.delete(event.automationId) ? Option.some(event) : Option.none();
              case "run-upserted":
                return view.ownsProject(event.run.projectId) ? Option.some(event) : Option.none();
              case "memory-upserted":
                return shown.has(event.memory.automationId) ? Option.some(event) : Option.none();
            }
          });
        });
      const scopeTodoEvents = <E, R>(stream: Stream.Stream<TodoStreamEvent, E, R>) =>
        Stream.suspend(() => {
          const shown = new Set<string>();
          return scopeStream(stream, (view, event): Option.Option<TodoStreamEvent> => {
            switch (event.type) {
              case "snapshot": {
                const todos = event.todos.filter((todo) => todo.ownerClientId === view.scope);
                shown.clear();
                for (const todo of todos) shown.add(todo.id);
                return Option.some({ ...event, todos });
              }
              case "todo-upserted":
                if (event.todo.ownerClientId !== view.scope) return Option.none();
                shown.add(event.todo.id);
                return Option.some(event);
              case "todo-deleted":
                return shown.delete(event.todoId) ? Option.some(event) : Option.none();
            }
          });
        });

      // Terminal-first threads are created with the generic "New terminal" placeholder.
      // The tracker buffers per-terminal input and, once a meaningful command is submitted,
      // surfaces a safe title used to auto-rename the thread on its first command.
      const terminalTitleTracker = new TerminalThreadTitleTracker();
      const resetTerminalTitleBuffer = (threadId: string, terminalId: string | null) =>
        Effect.sync(() => terminalTitleTracker.reset(threadId, terminalId));
      // Terminal auto-titles are best-effort metadata and must never block or fail terminal writes.
      const maybeAutoRenameTerminalThread = Effect.fnUntraced(function* (input: {
        threadId: string;
        terminalId: string;
        data: string;
      }) {
        const readModel = yield* orchestrationEngine.getReadModel();
        const thread = readModel.threads.find((entry) => entry.id === input.threadId);
        if (!thread) {
          return;
        }
        const nextTitle = terminalTitleTracker.consumeWrite({
          currentTitle: thread.title,
          data: input.data,
          terminalId: input.terminalId,
          threadId: input.threadId,
        });
        if (!nextTitle) {
          return;
        }
        yield* orchestrationEngine.dispatch({
          type: "thread.meta.update",
          commandId: CommandId.makeUnsafe(`server:terminal-title-rename:${crypto.randomUUID()}`),
          threadId: ThreadId.makeUnsafe(input.threadId),
          title: nextTitle,
        });
      });

      const stopLocalServerAndTrackedProjectRun = Effect.fnUntraced(function* (input: {
        pid: number;
        port: number;
      }) {
        const localServer =
          (yield* Effect.promise(() => listLocalServers())).servers.find(
            (server) => server.pid === input.pid && server.ports.includes(input.port),
          ) ?? null;
        const result = yield* Effect.promise(() => stopLocalServer(input, localServer));
        if (localServer?.isStoppable) {
          const devServers = yield* devServerManager.list;
          const trackedServer = findProjectDevServerForLocalServer({
            localServer,
            devServers: devServers.servers,
          });
          if (trackedServer) {
            yield* devServerManager
              .stop({ projectId: trackedServer.projectId })
              .pipe(Effect.catch(() => Effect.void));
          }
        }
        return result;
      });

      const loadServerConfig = Effect.gen(function* () {
        const keybindingsConfig = yield* keybindings.loadConfigState;
        const providerStatuses = yield* providerHealth.getStatuses;
        return {
          cwd: config.cwd,
          homeDir: config.homeDir,
          chatWorkspaceRoot: config.chatWorkspaceRoot,
          studioWorkspaceRoot: config.studioWorkspaceRoot,
          groupsWorkspaceRoot: config.groupsWorkspaceRoot,
          worktreesDir: config.worktreesDir,
          keybindingsConfigPath: config.keybindingsConfigPath,
          keybindings: keybindingsConfig.keybindings,
          defaultKeybindings: DEFAULT_RESOLVED_KEYBINDINGS,
          issues: keybindingsConfig.issues,
          providers: providerStatuses,
          availableEditors: resolveAvailableEditors(),
        };
      });

      const refreshGitStatusAfter = <A, E, R>(cwd: string, effect: Effect.Effect<A, E, R>) =>
        effect.pipe(
          Effect.tap(() =>
            gitStatusBroadcaster.refreshStatus(cwd).pipe(Effect.catchCause(() => Effect.void)),
          ),
        );

      const refreshGitStatusInBackground = (cwd: string) =>
        gitStatusBroadcaster.refreshStatus(cwd).pipe(
          Effect.catchCause(() => Effect.void),
          Effect.forkDetach,
          Effect.asVoid,
        );

      const validateArchiveWorktreeRemoval = (input: GitRemoveWorktreeInput) =>
        Effect.gen(function* () {
          if (!input.archiveCleanup) return;
          const { threadId, archiveSequence } = input.archiveCleanup;
          const events = yield* Stream.runCollect(
            orchestrationEngine.readThreadEventsThrough(
              threadId,
              Math.max(0, archiveSequence - 1),
              archiveSequence,
              ["thread.archived"],
            ),
          );
          const archiveEvent = [...events].find((event) => event.sequence === archiveSequence);
          const shell = Option.getOrUndefined(
            yield* projectionReadModelQuery.getThreadShellById(threadId),
          );
          if (
            archiveEvent?.type !== "thread.archived" ||
            !archiveEvent.payload.archivedAt ||
            !shell ||
            shell.archivedAt !== archiveEvent.payload.archivedAt ||
            (shell.session !== null && shell.session.status !== "stopped")
          ) {
            return yield* Effect.fail(
              new WsRpcError({ message: "Archive cleanup is no longer safe for this task." }),
            );
          }
          if (
            !(yield* isManagedWorktreePathCanonical({
              worktreesDir: config.worktreesDir,
              worktreePath: input.path,
            }))
          ) {
            return yield* Effect.fail(
              new WsRpcError({ message: "Archive cleanup only removes managed worktrees." }),
            );
          }
          // A detached HEAD may contain commits with no branch reference. Do
          // not silently make those commits unreachable through auto-cleanup.
          const branchContext = yield* git.readBranchContext(input.path);
          if (!branchContext.isRepo || branchContext.branch === null) {
            return yield* Effect.fail(
              new WsRpcError({ message: "Archive cleanup kept a worktree without a branch." }),
            );
          }
          const owners = yield* projectionReadModelQuery.listManagedWorktreeThreads();
          if (
            !(yield* archivedWorktreeHasNoOtherOwners({
              worktreePath: input.path,
              threadId,
              threads: owners,
            }))
          ) {
            return yield* Effect.fail(
              new WsRpcError({ message: "Another task still refers to this worktree." }),
            );
          }
          // Archive's terminal reactor is asynchronous. Close only sessions
          // opened before this archive event, preserving a newer restored one.
          yield* terminalManager.closeSessionsOpenedAtOrBefore({
            threadId,
            openedAtOrBefore: archiveEvent.payload.archivedAt,
          });
          const afterTerminalCleanup = Option.getOrUndefined(
            yield* projectionReadModelQuery.getThreadShellById(threadId),
          );
          if (afterTerminalCleanup?.archivedAt !== archiveEvent.payload.archivedAt) {
            return yield* Effect.fail(
              new WsRpcError({ message: "The task was restored during archive cleanup." }),
            );
          }
        });

      const pruneManagedWorktrees = pruneProjectedArchivedManagedWorktrees({
        homeDir: config.homeDir,
        worktreesDir: config.worktreesDir,
        snapshotQuery: projectionReadModelQuery,
        git,
      }).pipe(
        // A retention failure must not present as an empty inventory: fall back
        // to a plain scan so listing callers still see the real worktrees.
        Effect.catchCause((cause) =>
          Effect.logWarning("managed worktree retention failed", {
            cause: String(cause),
          }).pipe(
            Effect.andThen(
              listManagedWorktrees({ worktreesDir: config.worktreesDir, git }).pipe(
                Effect.catchCause((listCause) =>
                  Effect.logWarning("managed worktree inventory scan failed", {
                    cause: String(listCause),
                  }).pipe(Effect.as([])),
                ),
              ),
            ),
          ),
        ),
      );
      const getOrchestrationHighWaterSequence = orchestrationEngine.getEventHighWaterSequence.pipe(
        Effect.mapError((cause) =>
          toWsRpcError(cause, "Failed to capture orchestration high-water sequence"),
        ),
      );

      const SHELL_STREAM_EVENT_CACHE_MAX_ENTRIES = 256;
      const shellStreamEventCache = new Map<string, Option.Option<OrchestrationShellStreamEvent>>();
      const shellStreamEventInFlight = new Map<
        string,
        Deferred.Deferred<Option.Option<OrchestrationShellStreamEvent>>
      >();

      const resolveCachedShellStreamEvent = (
        cacheKey: string,
        load: () => Effect.Effect<Option.Option<OrchestrationShellStreamEvent>, never>,
      ): Effect.Effect<Option.Option<OrchestrationShellStreamEvent>, never> =>
        Effect.suspend(() => {
          const cached = shellStreamEventCache.get(cacheKey);
          if (cached !== undefined) {
            shellStreamEventCache.delete(cacheKey);
            shellStreamEventCache.set(cacheKey, cached);
            return Effect.succeed(cached);
          }
          const inFlight = shellStreamEventInFlight.get(cacheKey);
          if (inFlight !== undefined) {
            return Deferred.await(inFlight);
          }
          return Effect.uninterruptible(
            Effect.gen(function* () {
              const deferred = yield* Deferred.make<Option.Option<OrchestrationShellStreamEvent>>();
              shellStreamEventInFlight.set(cacheKey, deferred);
              const resolved = yield* load().pipe(
                Effect.ensuring(
                  Effect.sync(() => {
                    shellStreamEventInFlight.delete(cacheKey);
                  }),
                ),
              );
              shellStreamEventCache.set(cacheKey, resolved);
              while (shellStreamEventCache.size > SHELL_STREAM_EVENT_CACHE_MAX_ENTRIES) {
                const oldestKey = shellStreamEventCache.keys().next().value;
                if (oldestKey === undefined) break;
                shellStreamEventCache.delete(oldestKey);
              }
              yield* Deferred.succeed(deferred, resolved);
              return resolved;
            }),
          );
        });

      const toShellStreamEvent = (
        event: OrchestrationEvent,
      ): Effect.Effect<Option.Option<OrchestrationShellStreamEvent>, never> => {
        switch (event.type) {
          case "space.created":
          case "space.meta-updated":
            return resolveCachedShellStreamEvent(
              `${event.sequence}:${event.type}:${event.payload.spaceId}`,
              () =>
                projectionReadModelQuery.getSpaceShellById(event.payload.spaceId).pipe(
                  Effect.map((space) =>
                    Option.map(space, (nextSpace) => ({
                      kind: "space-upserted" as const,
                      sequence: event.sequence,
                      space: nextSpace,
                    })),
                  ),
                  Effect.catch(() => Effect.succeed(Option.none())),
                ),
            );
          case "space.order-updated":
            return Effect.succeed(
              Option.some({
                kind: "space-order-updated" as const,
                sequence: event.sequence,
                orderedSpaceIds: event.payload.orderedSpaceIds,
              }),
            );
          case "space.deleted":
            return Effect.succeed(
              Option.some({
                kind: "space-removed" as const,
                sequence: event.sequence,
                spaceId: event.payload.spaceId,
                updatedAt: event.payload.deletedAt,
              }),
            );
          case "project.created":
          case "project.meta-updated":
            return resolveCachedShellStreamEvent(
              `${event.sequence}:${event.type}:${event.payload.projectId}`,
              () =>
                projectionReadModelQuery.getProjectShellById(event.payload.projectId).pipe(
                  Effect.map((project) =>
                    Option.map(project, (nextProject) => ({
                      kind: "project-upserted" as const,
                      sequence: event.sequence,
                      project: nextProject,
                    })),
                  ),
                  Effect.catch(() => Effect.succeed(Option.none())),
                ),
            );
          case "project.deleted":
            return Effect.succeed(
              Option.some({
                kind: "project-removed" as const,
                sequence: event.sequence,
                projectId: event.payload.projectId,
              }),
            );
          case "thread.deleted":
            return Effect.succeed(
              Option.some({
                kind: "thread-removed" as const,
                sequence: event.sequence,
                threadId: event.payload.threadId,
              }),
            );
          default:
            if (event.aggregateKind !== "thread") return Effect.succeed(Option.none());
            return resolveCachedShellStreamEvent(
              `${event.sequence}:thread:${String(event.aggregateId)}`,
              () =>
                projectionReadModelQuery
                  .getThreadShellById(ThreadId.makeUnsafe(String(event.aggregateId)))
                  .pipe(
                    Effect.map((thread) =>
                      Option.map(thread, (nextThread) => ({
                        kind: "thread-upserted" as const,
                        sequence: event.sequence,
                        thread: nextThread,
                      })),
                    ),
                    Effect.catch(() => Effect.succeed(Option.none())),
                  ),
            );
        }
      };

      const rpcEffect = <A, E, R>(effect: Effect.Effect<A, E, R>, fallbackMessage: string) =>
        effect.pipe(Effect.mapError((cause) => toWsRpcError(cause, fallbackMessage)));

      const tasksEnabled = isServerBetaFeatureEnabled("tasks");
      const tasksUnavailableError = () =>
        new WsRpcError({
          message: "Tasks is unavailable on this server.",
          code: TASKS_UNAVAILABLE_ERROR_CODE,
          retryable: false,
        });
      const whenTasksEnabled = <A, E, R>(effect: Effect.Effect<A, E, R>) =>
        tasksEnabled ? effect : Effect.fail(tasksUnavailableError());
      // Beta only, like the gateway tool that publishes them: a Stable server
      // serves no visual documents even if one is somehow on disk.
      const inlineVisualsEnabled = isServerBetaFeatureEnabled(INLINE_VISUALS_BETA_FEATURE);

      const toProjectProvisionRpcError = (cause: unknown) =>
        cause instanceof GitHubProjectProvisioningError
          ? new WsRpcError({
              message: cause.message,
              code: cause.code,
              retryable: cause.retryable,
            })
          : toWsRpcError(cause, "Failed to clone and add the GitHub project");

      const findRegisteredProjectId = (workspaceRoot: string) =>
        orchestrationEngine
          .getReadModel()
          .pipe(
            Effect.map(
              (readModel) =>
                readModel.projects.find(
                  (project) =>
                    project.kind === "project" &&
                    project.deletedAt === null &&
                    workspaceRootsEqual(project.workspaceRoot, workspaceRoot),
                )?.id ?? null,
            ),
          );

      // Resolves the caller's library root while enforcing the same
      // group-container gate ProjectAgentService applies: the project must
      // exist and be a group/studio container. The coordinator config is
      // optional — the library works before setup and honors `libraryPath`
      // overrides when configured.
      const resolveGroupLibrary = (projectId: ProjectId) =>
        Effect.gen(function* () {
          if (!isServerGroupsEnabled()) {
            return yield* new WsRpcError({ message: GROUPS_BETA_ONLY_MESSAGE });
          }
          yield* requireClientProject(projectId);
          const shell = yield* projectionReadModelQuery
            .getProjectShellById(projectId)
            .pipe(Effect.mapError(() => new WsRpcError({ message: "Failed to load project." })));
          const allowed =
            Option.isSome(shell) &&
            isGroupCoordinatorHostProject({
              kind: shell.value.kind,
              workspaceRoot: shell.value.workspaceRoot,
              groupsWorkspaceRoot: config.groupsWorkspaceRoot,
              studioWorkspaceRoot: config.studioWorkspaceRoot,
            });
          if (!allowed) {
            return yield* new WsRpcError({
              message: "The hub library is only available on hub containers.",
            });
          }
          const agentConfig = yield* projectAgentRepository
            .getConfig(projectId)
            .pipe(
              Effect.mapError(
                () => new WsRpcError({ message: "Failed to load project coordinator." }),
              ),
            )
            .pipe(Effect.map(Option.getOrNull));
          const root = yield* resolveLibraryRoot({
            stateDir: config.stateDir,
            projectId,
            libraryPath: agentConfig?.libraryPath,
          });
          yield* assertLibraryRootLocation({
            root,
            stateDir: config.stateDir,
            groupsWorkspaceRoot: config.groupsWorkspaceRoot,
            studioWorkspaceRoot: config.studioWorkspaceRoot,
            isCustomPath: agentConfig?.libraryPath !== undefined,
            projectId,
          });
          return {
            root,
            agentConfig,
            libraryIsManaged: agentConfig?.libraryPath === undefined,
          };
        });

      // Push is detached from the request (still serialized on the library
      // root): a dead or credential-prompting remote must not stall writes.
      const pushGroupLibraryInBackground = (
        root: string,
        agentConfig: {
          libraryRemoteUrl?: string | undefined;
          libraryPushOnChange?: boolean | undefined;
        } | null,
      ) =>
        Effect.forkDetach(
          withLibraryQueue(
            root,
            pushLibraryIfConfigured({
              git,
              root,
              libraryRemoteUrl: agentConfig?.libraryRemoteUrl,
              libraryPushOnChange: agentConfig?.libraryPushOnChange,
            }),
          ),
        );

      const requireLoopbackOwner = (message: string) =>
        Effect.gen(function* () {
          yield* requireWsOwnerSession;
          if (!isLoopbackHost(config.host) || config.publicUrl !== undefined) {
            return yield* Effect.fail(new WsRpcError({ message }));
          }
        });
      const requireOwner = requireLoopbackOwner(
        "External MCP management is available only on a loopback-only instance.",
      );
      // Connectors: available in Stable and Beta. Sign-in redirects to this
      // machine's loopback port, so only a loopback-only instance can finish it.
      const requireConnectorsOwner = Effect.gen(function* () {
        if (!mcpConnectors.enabled) {
          return yield* Effect.fail(
            new WsRpcError({
              message: "Connectors are unavailable on this server.",
              code: "mcp-connectors-unavailable",
              retryable: false,
            }),
          );
        }
        yield* requireLoopbackOwner(
          "Connectors can be managed only on the computer running Saint.",
        );
      });
      const connectorRpc = <A>(
        effect: Effect.Effect<A, McpConnectorError>,
        fallbackMessage: string,
      ) =>
        requireConnectorsOwner.pipe(
          Effect.andThen(
            effect.pipe(
              Effect.mapError(
                (error) =>
                  new WsRpcError({
                    message: error.message,
                    ...(error.code ? { code: error.code } : {}),
                  }),
              ),
            ),
          ),
          Effect.mapError((cause) => toWsRpcError(cause, fallbackMessage)),
        );

      const handlers = AdmittedWsFeatureRpcGroup.of({
        [ORCHESTRATION_WS_METHODS.settleTurnDispatch]: ({ command }) =>
          rpcEffect(
            Effect.gen(function* () {
              yield* requireClientCommand(command);
              const { command: normalizedCommand } = yield* normalizeDispatchCommand({ command });
              const attachmentPrincipal = yield* CurrentManagedAttachmentPrincipal;
              return yield* runtimeStartup
                .enqueueCommand(
                  orchestrationEngine.dispatch(normalizedCommand, {
                    attachmentPrincipal,
                    settleOnly: true,
                  }),
                )
                .pipe(
                  Effect.map(({ sequence }) => ({ status: "accepted" as const, sequence })),
                  Effect.catchTag("OrchestrationCommandPreviouslyRejectedError", (error) =>
                    Effect.succeed({ status: "rejected" as const, message: error.detail }),
                  ),
                );
            }),
            "Failed to resolve the original message delivery.",
          ),
        [ORCHESTRATION_WS_METHODS.dispatchCommand]: (command) =>
          rpcEffect(
            Effect.gen(function* () {
              // Refuse creating or re-kinding a Hub if the shared feature policy disables it.
              if (!isServerGroupsEnabled() && isGroupProjectCommand(command)) {
                return yield* Effect.fail(new WsRpcError({ message: GROUPS_BETA_ONLY_MESSAGE }));
              }
              yield* requireClientCommand(command);
              const { command: normalizedCommand, prepareWorkspaceRoot } =
                yield* normalizeDispatchCommand({ command });
              // A paused/archived group's coordinator must not run turns —
              // the picker filters them out, but the server enforces it.
              if (normalizedCommand.type === "thread.turn.start") {
                yield* projectAgentService.assertGroupCoordinatorTurnAllowed({
                  threadId: normalizedCommand.threadId,
                });
              }
              const result = yield* dispatchOrchestrationCommand(normalizedCommand);
              // Only scaffold managed workspace-root subdirectories (Inbox/Outbox/work/outputs)
              // AFTER the decider has accepted the command. A rejected dispatch (e.g. a
              // cross-kind workspace-root ownership conflict) must never mutate the filesystem.
              if (prepareWorkspaceRoot) {
                yield* prepareWorkspaceRoot;
              }
              if (normalizedCommand.type === "thread.archive") {
                yield* Effect.forkDetach(pruneManagedWorktrees);
              }
              return result;
            }),
            "Failed to dispatch orchestration command",
          ),
        [ORCHESTRATION_WS_METHODS.importThread]: (input) =>
          rpcEffect(importThread(input), "Failed to import thread"),
        [ORCHESTRATION_WS_METHODS.listProjectImports]: (input) =>
          rpcEffect(projectImports.listProjectImports(input), "Failed to find local projects"),
        [ORCHESTRATION_WS_METHODS.loadProjectImportHistory]: (input) =>
          rpcEffect(
            projectImports.loadProjectImportHistory(input),
            "Failed to load imported history",
          ),
        [ORCHESTRATION_WS_METHODS.importProject]: (input) =>
          rpcEffect(projectImports.importProject(input), "Failed to import project"),
        [ORCHESTRATION_WS_METHODS.regenerateThreadTitle]: (input) =>
          requireClientThread(input.threadId).pipe(
            Effect.andThen(
              rpcEffect(
                providerCommandReactor.regenerateThreadTitle(input),
                "Failed to regenerate thread title",
              ),
            ),
          ),
        [ORCHESTRATION_WS_METHODS.getSnapshot]: () =>
          rpcEffect(
            projectionReadModelQuery.getSnapshot().pipe(Effect.flatMap(scopeSnapshot)),
            "Failed to load orchestration snapshot",
          ),
        [ORCHESTRATION_WS_METHODS.getShellSnapshot]: () =>
          rpcEffect(
            projectionReadModelQuery.getShellSnapshot().pipe(Effect.flatMap(scopeSnapshot)),
            "Failed to load orchestration shell snapshot",
          ),
        [ORCHESTRATION_WS_METHODS.getThreadDetailSnapshot]: (input) =>
          rpcEffect(
            Effect.gen(function* () {
              if (!(yield* clientVisibleThread(input.threadId))) return null;
              return yield* projectionReadModelQuery
                .getThreadDetailSnapshotById(input.threadId)
                .pipe(Effect.map(Option.getOrNull));
            }),
            "Failed to load orchestration thread detail snapshot",
          ),
        [ORCHESTRATION_WS_METHODS.searchThreads]: (input) =>
          rpcEffect(
            Effect.gen(function* () {
              // Filter by owner inside the query: filtering after LIMIT left a scoped client with
              // few or no hits when other clients' threads matched first.
              const scope = yield* CurrentClientScope;
              return yield* threadSearchQuery.searchThreads(input, scope);
            }),
            "Failed to search threads",
          ),
        [ORCHESTRATION_WS_METHODS.repairState]: () =>
          rpcEffect(orchestrationEngine.repairState(), "Failed to repair orchestration state"),
        [ORCHESTRATION_WS_METHODS.getThreadTranscript]: (input) =>
          requireClientThread(input.threadId).pipe(
            Effect.andThen(
              rpcEffect(
                Effect.gen(function* () {
                  const binding = yield* providerSessionDirectory.getBinding(input.threadId);
                  if (Option.isNone(binding)) return { provider: null, transcriptPath: null };
                  const settings = yield* serverSettings.getSettings;
                  const claudeHome = settings.providers.claudeAgent.homePath.trim();
                  const codex = settings.providers.codex;
                  const transcriptPath = yield* Effect.promise(() =>
                    resolveProviderTranscriptPath({
                      provider: binding.value.provider,
                      resumeCursor: binding.value.resumeCursor,
                      homes: {
                        // An isolated Claude home keeps its config in `<home>/.claude`.
                        claudeConfigDirs: claudeHome ? [`${claudeHome}/.claude`] : [],
                        codexHomes: [
                          codex.homePath,
                          ...codex.accounts.flatMap((account) => [
                            account.homePath,
                            account.shadowHomePath,
                          ]),
                        ],
                      },
                    }).catch(() => null),
                  );
                  return { provider: binding.value.provider, transcriptPath };
                }),
                "Failed to locate the thread transcript",
              ),
            ),
          ),
        [ORCHESTRATION_WS_METHODS.getTurnDiff]: (input) =>
          requireClientThread(input.threadId).pipe(
            Effect.andThen(
              rpcEffect(checkpointDiffQuery.getTurnDiff(input), "Failed to load turn diff"),
            ),
          ),
        [ORCHESTRATION_WS_METHODS.getFullThreadDiff]: (input) =>
          requireClientThread(input.threadId).pipe(
            Effect.andThen(
              rpcEffect(
                checkpointDiffQuery.getFullThreadDiff(input),
                "Failed to load full thread diff",
              ),
            ),
          ),
        [ORCHESTRATION_WS_METHODS.getInlineVisual]: (input) =>
          requireClientThread(input.threadId).pipe(
            Effect.andThen(
              inlineVisualsEnabled
                ? rpcEffect(
                    Effect.tryPromise(() =>
                      readInlineVisual({
                        attachmentsDir: config.attachmentsDir,
                        threadId: input.threadId,
                        visualId: input.visualId,
                      }),
                    ),
                    "Failed to load visual",
                  ).pipe(
                    Effect.flatMap((html) =>
                      html === null
                        ? Effect.fail(
                            new WsRpcError({
                              message: "This visual is no longer available.",
                              code: "inline-visual-missing",
                              retryable: false,
                            }),
                          )
                        : Effect.succeed({ visualId: input.visualId, html }),
                    ),
                  )
                : Effect.fail(
                    new WsRpcError({
                      message: "Inline visuals are unavailable on this server.",
                      code: "inline-visuals-unavailable",
                      retryable: false,
                    }),
                  ),
            ),
          ),
        [ORCHESTRATION_WS_METHODS.replayEvents]: (input) => {
          const fromSequenceExclusive = clamp(input.fromSequenceExclusive, {
            maximum: Number.MAX_SAFE_INTEGER,
            minimum: 0,
          });
          const replay =
            input.threadId === undefined
              ? orchestrationEngine.readEvents(fromSequenceExclusive)
              : orchestrationEngine.readThreadEvents(
                  input.threadId,
                  fromSequenceExclusive,
                  THREAD_DETAIL_EVENT_TYPES,
                );
          return rpcEffect(
            Stream.runCollect(
              keepClientEvents(replay).pipe(Stream.map(sanitizeOrchestrationEventProviderOptions)),
            ).pipe(Effect.map((events) => Array.from(events))),
            "Failed to replay orchestration events",
          );
        },
        [ORCHESTRATION_WS_METHODS.listProviderDeliveryBlockers]: (input) =>
          requireClientThread(input.threadId).pipe(
            Effect.andThen(
              rpcEffect(
                providerCommandReactor
                  .listBlockingDeliveries({
                    ...(input.threadId === undefined ? {} : { threadId: input.threadId }),
                    limit: input.limit ?? 50,
                  })
                  .pipe(
                    Effect.flatMap((blockers) =>
                      Effect.map(clientView, (view) =>
                        view === null
                          ? blockers
                          : blockers.filter((b) => view.ownsThread(b.threadId)),
                      ),
                    ),
                  ),
                "Failed to load provider delivery blockers",
              ),
            ),
          ),
        [ORCHESTRATION_WS_METHODS.prepareQuitResume]: (input) =>
          rpcEffect(
            // Gated as a whole (not just its dispatches) so the record can never be
            // written while startup is still claiming the previous quit's record.
            runtimeStartup.enqueueCommand(
              prepareQuitResume({
                request: input,
                recordPath: config.quitResumeStatePath,
                getReadModel: orchestrationEngine.getReadModel,
                dispatch: dispatchOrchestrationCommand,
              }),
            ),
            "Failed to prepare chats for resume after quit",
          ),
        [ORCHESTRATION_WS_METHODS.reconcileProviderDelivery]: (input) =>
          requireClientThread(input.threadId).pipe(
            Effect.andThen(
              rpcEffect(
                Effect.gen(function* () {
                  const principal = yield* CurrentManagedAttachmentPrincipal;
                  const result = yield* providerCommandReactor.reconcileDelivery({
                    eventSequence: input.eventSequence,
                    threadId: input.threadId,
                    expectedState: input.expectedState,
                    outcome: input.outcome,
                    reconciledBy: `${principal.ownerKind}:${principal.ownerId}`,
                    ...(input.note === undefined ? {} : { note: input.note }),
                  });
                  if (result === null) {
                    return yield* new WsRpcError({
                      message:
                        "Provider delivery no longer matches the requested thread and blocking state.",
                      code: "PROVIDER_DELIVERY_RECONCILIATION_CONFLICT",
                      retryable: false,
                    });
                  }
                  return result;
                }),
                "Failed to reconcile provider delivery",
              ),
            ),
          ),
        [ORCHESTRATION_WS_METHODS.subscribeShell]: (_, { clientId }) =>
          streamAdmission.guard(
            clientId,
            { key: "orchestration.shell" },
            makeCursorSafeSnapshotLiveStream({
              // Keyed per subscriber: concurrent clients hitting the same
              // stale fence are independent first offenses, not one chain.
              resnapshotEscalation: {
                streamKey: `${clientId}:orchestration.shell`,
                tracker: resnapshotEscalationTracker,
              },
              subscribeLive: orchestrationEngine.subscribeDomainEvents.pipe(
                Effect.map((stream) =>
                  keepClientEvents(stream.pipe(Stream.filter(isShellRelevantEvent))),
                ),
              ),
              liveBufferOptions: {
                label: "orchestration.shell",
                onDroppedEvents: () => Effect.void,
              },
              snapshot: projectionReadModelQuery.getShellSnapshot().pipe(
                Effect.flatMap(scopeSnapshot),
                Effect.mapError((cause) => toWsRpcError(cause, "Failed to load shell snapshot")),
              ),
              snapshotSequence: (snapshot) => snapshot.snapshotSequence,
              getHighWaterSequence: getOrchestrationHighWaterSequence,
              replay: (fromSequenceExclusive, throughSequenceInclusive) =>
                orchestrationEngine
                  .readEventsThrough(fromSequenceExclusive, throughSequenceInclusive)
                  .pipe(
                    Stream.filter(isShellRelevantEvent),
                    keepClientEvents,
                    Stream.mapError((cause) =>
                      toWsRpcError(cause, "Failed to replay shell events"),
                    ),
                  ),
            }).pipe(
              Stream.mapEffect((item) =>
                item.kind === "snapshot"
                  ? Effect.succeed(
                      Option.some<OrchestrationShellStreamItem>({
                        kind: "snapshot",
                        snapshot: item.snapshot,
                      }),
                    )
                  : item.kind === "event"
                    ? toShellStreamEvent(item.event)
                    : // The shell stream never opts into batched replay.
                      Effect.succeed(Option.none<OrchestrationShellStreamItem>()),
              ),
              Stream.flatMap((item) =>
                Option.isSome(item) ? Stream.succeed(item.value) : Stream.empty,
              ),
            ),
          ),
        [ORCHESTRATION_WS_METHODS.unsubscribeShell]: () => Effect.void,
        [ORCHESTRATION_WS_METHODS.subscribeThread]: (input, { clientId }) =>
          Stream.unwrap(
            Effect.map(clientVisibleThread(input.threadId), (visible) =>
              !visible
                ? Stream.fail(
                    new WsRpcError({
                      message: `Thread detail snapshot not found for thread ${input.threadId}.`,
                      code: "THREAD_SNAPSHOT_NOT_FOUND",
                      retryable: false,
                    }),
                  )
                : streamAdmission.guard(
                    clientId,
                    {
                      key: `orchestration.thread:${input.threadId}`,
                      threadId: input.threadId,
                    },
                    makeCursorSafeSnapshotLiveStream({
                      // Keyed per subscriber: concurrent clients hitting the same
                      // stale fence are independent first offenses, not one chain.
                      resnapshotEscalation: {
                        streamKey: `${clientId}:orchestration.thread:${input.threadId}`,
                        tracker: resnapshotEscalationTracker,
                      },
                      // Cursor resume: a client holding cached detail replays only the
                      // gap. Out-of-range cursors (negative or overflowing gap) fall
                      // back to the snapshot inside the stream factory.
                      resumeFromSequence: input.afterSequence,
                      // Opted-in clients get the whole gap as one item and apply it in a
                      // single store update, so a stale cached turn does not replay its
                      // intermediate states on screen.
                      batchReplay: input.batchReplay,
                      // A hard-purged thread leaves no rows to replay while the journal
                      // head stays above the cursor, so the gap check alone would
                      // accept the resume and stream nothing. Falling through to the
                      // snapshot path surfaces THREAD_SNAPSHOT_NOT_FOUND instead.
                      // The shell read shares the detail loader's active-thread
                      // predicate but skips hydrating and validating the transcript,
                      // which the resume path would discard for a boolean anyway.
                      resumeSubjectExists: projectionReadModelQuery
                        .threadIdExistsActive(input.threadId)
                        .pipe(
                          Effect.mapError((cause) =>
                            toWsRpcError(cause, "Failed to verify thread before cursor resume"),
                          ),
                        ),
                      ...(orchestrationEngine.countThreadEventsThrough
                        ? {
                            countResumeGap: (
                              fromSequenceExclusive: number,
                              throughSequenceInclusive: number,
                              limit: number,
                            ) =>
                              orchestrationEngine.countThreadEventsThrough!(
                                input.threadId,
                                fromSequenceExclusive,
                                throughSequenceInclusive,
                                THREAD_DETAIL_EVENT_TYPES,
                                limit,
                              ).pipe(
                                Effect.mapError((cause) =>
                                  toWsRpcError(
                                    cause,
                                    "Failed to count thread events before cursor resume",
                                  ),
                                ),
                              ),
                          }
                        : {}),
                      onResnapshotRequired: (report) =>
                        recordThreadResnapshotRequired(input.threadId, report),
                      subscribeLive: (orchestrationEngine.subscribeThreadDomainEvents
                        ? orchestrationEngine.subscribeThreadDomainEvents(input.threadId)
                        : orchestrationEngine.subscribeDomainEvents
                      ).pipe(
                        Effect.map((stream) =>
                          stream.pipe(
                            Stream.filter((event) => isThreadDetailEventFor(event, input.threadId)),
                            Stream.map(sanitizeOrchestrationEventProviderOptions),
                          ),
                        ),
                      ),
                      liveBufferOptions: {
                        label: "orchestration.thread-detail",
                        onDroppedEvents: (report) =>
                          recordThreadStreamOverflow(input.threadId, report),
                      },
                      snapshot: loadThreadDetailSnapshotWithBootstrapWait(input.threadId).pipe(
                        Effect.flatMap(
                          Option.match({
                            onNone: () =>
                              projectionReadModelQuery.getSnapshotSequence().pipe(
                                Effect.map(({ snapshotSequence }) => ({
                                  detail: Option.none<OrchestrationThreadDetailSnapshot>(),
                                  snapshotSequence,
                                })),
                              ),
                            onSome: (detail) =>
                              Effect.succeed({
                                detail: Option.some(detail),
                                snapshotSequence: detail.snapshotSequence,
                              }),
                          }),
                        ),
                        Effect.mapError((cause) =>
                          toWsRpcError(cause, "Failed to load thread snapshot"),
                        ),
                      ),
                      snapshotSequence: (snapshot) => snapshot.snapshotSequence,
                      getHighWaterSequence: getOrchestrationHighWaterSequence,
                      replay: (fromSequenceExclusive, throughSequenceInclusive) =>
                        orchestrationEngine
                          .readThreadEventsThrough(
                            input.threadId,
                            fromSequenceExclusive,
                            throughSequenceInclusive,
                            THREAD_DETAIL_EVENT_TYPES,
                          )
                          .pipe(
                            Stream.filter((event) => isThreadDetailEventFor(event, input.threadId)),
                            Stream.map(sanitizeOrchestrationEventProviderOptions),
                            Stream.mapError((cause) =>
                              toWsRpcError(cause, "Failed to replay thread events"),
                            ),
                          ),
                    }).pipe(
                      Stream.flatMap((item) => {
                        if (item.kind === "event") {
                          return Stream.succeed<OrchestrationThreadStreamItem>({
                            kind: "event",
                            event: item.event,
                          });
                        }
                        if (item.kind === "replay") {
                          return Stream.succeed<OrchestrationThreadStreamItem>({
                            kind: "replay",
                            events: item.events,
                          });
                        }
                        // A silently empty snapshot would leave the client waiting forever
                        // for thread history; fail identifiably so it can surface the state.
                        return Option.isSome(item.snapshot.detail)
                          ? Stream.succeed<OrchestrationThreadStreamItem>({
                              kind: "snapshot",
                              snapshot: item.snapshot.detail.value,
                            })
                          : Stream.fail(
                              new WsRpcError({
                                message: `Thread detail snapshot not found for thread ${input.threadId}.`,
                                code: "THREAD_SNAPSHOT_NOT_FOUND",
                                retryable: false,
                              }),
                            );
                      }),
                      trackSidechatVisibility(input.threadId),
                    ),
                  ),
            ),
          ),
        [ORCHESTRATION_WS_METHODS.unsubscribeThread]: () => Effect.void,
        [WS_METHODS.subscribeOrchestrationDomainEvents]: (_, { clientId }) =>
          streamAdmission.guard(
            clientId,
            { key: "orchestration.domain-events" },
            bufferLiveUiStream(
              keepClientEvents(orchestrationEngine.streamDomainEvents).pipe(
                Stream.map(sanitizeOrchestrationEventProviderOptions),
              ),
              {
                label: "orchestration.domain-events",
              },
            ),
          ),

        [WS_METHODS.projectsListDirectories]: (input) =>
          rpcEffect(
            workspaceEntries.listDirectories(input),
            "Failed to list workspace directories",
          ),
        [WS_METHODS.projectsSearchEntries]: (input) =>
          rpcEffect(workspaceEntries.search(input), "Failed to search workspace entries"),
        [WS_METHODS.projectsSearchContent]: (input) =>
          rpcEffect(workspaceEntries.searchContent(input), "Failed to search workspace content"),
        [WS_METHODS.projectsPrewarmSearchIndex]: (input) =>
          rpcEffect(
            workspaceEntries.prewarmSearchIndex(input),
            "Failed to prewarm workspace search index",
          ),
        [WS_METHODS.projectsDiscoverScripts]: (input) =>
          rpcEffect(workspaceEntries.discoverScripts(input), "Failed to discover project scripts"),
        [WS_METHODS.projectsSearchLocalEntries]: (input) =>
          rpcEffect(workspaceEntries.searchLocal(input), "Failed to search local entries"),
        [WS_METHODS.projectsReadFile]: (input) =>
          rpcEffect(workspaceFileSystem.readFile(input), "Failed to read workspace file"),
        [WS_METHODS.projectsSubscribeFileChange]: (input, { clientId }) =>
          streamAdmission.guard(
            clientId,
            { key: `projects.file-change:${input.cwd}\0${input.relativePath}` },
            watchWorkspaceFile(input).pipe(
              Stream.mapError(
                (cause) =>
                  new WsRpcError({
                    message:
                      cause instanceof Error && cause.message.length > 0
                        ? cause.message
                        : "Failed to watch workspace file",
                    code: "PROJECT_FILE_WATCH_FAILED",
                    retryable: false,
                    cause,
                  }),
              ),
            ),
          ),
        [WS_METHODS.projectsSubscribeWorkspaceChange]: (input, { clientId }) => {
          const streamKey = projectWorkspaceChangeStreamKey(input);
          return streamAdmission.guard(
            clientId,
            { key: streamKey },
            watchWorkspaceDirectories(input, {
              onChanged: () => {
                clearWorkspaceIndexCache(input.cwd);
              },
            }).pipe(
              Stream.mapError(
                (cause) =>
                  new WsRpcError({
                    message:
                      cause instanceof Error && cause.message.length > 0
                        ? cause.message
                        : "Failed to watch workspace directories",
                    code: "PROJECT_WORKSPACE_WATCH_FAILED",
                    retryable: false,
                    cause,
                  }),
              ),
            ),
          );
        },
        [WS_METHODS.projectsResolveWorkspaceFileReferences]: (input) =>
          rpcEffect(
            workspaceEntries.resolveFileReferences(input),
            "Failed to resolve workspace file references",
          ),
        [WS_METHODS.projectsResolveOutOfRootFileReference]: (input) =>
          rpcEffect(
            Effect.promise(async () => ({
              fullPath: await resolveOutOfRootFileReference({
                workspaceRoot: input.cwd,
                relativePath: input.relativePath,
                homeDir: config.homeDir,
              }),
            })),
            "Failed to resolve file reference outside the workspace",
          ),
        [WS_METHODS.projectsCreateHtmlPreviewGrant]: (input) =>
          rpcEffect(
            Effect.tryPromise(() => createHtmlPreviewGrant({ requestedPath: input.path })),
            "Failed to create HTML preview grant",
          ),
        [WS_METHODS.projectsCreateLocalFilePreviewGrant]: (input) =>
          rpcEffect(
            Effect.promise(() => createLocalPreviewGrant({ requestedPath: input.path })),
            "Failed to create local file preview grant",
          ),
        [WS_METHODS.editorDebugStart]: (input, { clientId }) =>
          requireNativeEditor.pipe(
            Effect.andThen(() => requireWsOwnerSession),
            Effect.andThen(() => canonicalizeProjectWorkspaceRoot(input.cwd)),
            Effect.andThen((cwd) =>
              rpcEffect(
                Effect.tryPromise({
                  try: (signal) => editorDebug.start(String(clientId), { ...input, cwd }, signal),
                  catch: (cause) =>
                    cause instanceof Error ? cause : new Error("Debug launch failed."),
                }),
                "Debug launch failed",
              ),
            ),
          ),
        [WS_METHODS.editorDebugAction]: (input, { clientId }) =>
          requireNativeEditor.pipe(
            Effect.andThen(() => requireWsOwnerSession),
            Effect.andThen(() =>
              rpcEffect(
                Effect.tryPromise({
                  try: () => editorDebug.action(String(clientId), input),
                  catch: (cause) =>
                    cause instanceof Error ? cause : new Error("Debug command failed."),
                }),
                "Debug command failed",
              ),
            ),
          ),
        [WS_METHODS.editorDebugPoll]: (input, { clientId }) =>
          requireNativeEditor.pipe(
            Effect.andThen(() => requireWsOwnerSession),
            Effect.andThen(() =>
              rpcEffect(
                Effect.try({
                  try: () => editorDebug.poll(String(clientId), input.sessionId, input.after),
                  catch: (cause) =>
                    cause instanceof Error ? cause : new Error("Debug session is unavailable."),
                }),
                "Debug session is unavailable",
              ),
            ),
          ),
        [WS_METHODS.editorIntelligence]: (input, { clientId }) =>
          requireNativeEditor.pipe(
            Effect.andThen(() => requireWsOwnerSession),
            Effect.andThen(() => canonicalizeProjectWorkspaceRoot(input.cwd)),
            Effect.andThen((cwd) =>
              rpcEffect(
                Effect.tryPromise({
                  try: (signal) =>
                    editorLanguages.request(String(clientId), { ...input, cwd }, signal),
                  catch: (cause) =>
                    cause instanceof Error ? cause : new Error("Language service failed."),
                }),
                "Language service failed",
              ),
            ),
          ),
        [WS_METHODS.projectsWriteFile]: (input) =>
          workspaceFileSystem.writeFile(input).pipe(
            Effect.mapError((cause) =>
              cause instanceof WorkspaceFileConflictError
                ? new WsRpcError({
                    message: cause.message,
                    code: WORKSPACE_FILE_WRITE_CONFLICT_CODE,
                    retryable: false,
                  })
                : cause instanceof WorkspaceFileDeletedError
                  ? new WsRpcError({
                      message: cause.message,
                      code: "WORKSPACE_FILE_DELETED",
                      retryable: false,
                    })
                  : toWsRpcError(cause, "Failed to write workspace file"),
            ),
          ),
        [WS_METHODS.projectsCreateEntry]: (input) =>
          workspaceFileSystem
            .createEntry(input)
            .pipe(
              Effect.mapError((cause) =>
                explorerEntryRpcError(cause, "Failed to create the entry"),
              ),
            ),
        [WS_METHODS.projectsDeleteEntry]: (input) =>
          workspaceFileSystem
            .deleteEntry(input)
            .pipe(
              Effect.mapError((cause) =>
                explorerEntryRpcError(cause, "Failed to delete the entry"),
              ),
            ),
        [WS_METHODS.projectsMoveEntry]: (input) =>
          workspaceFileSystem
            .moveEntry(input)
            .pipe(
              Effect.mapError((cause) => explorerEntryRpcError(cause, "Failed to move the entry")),
            ),
        [WS_METHODS.projectsRenameEntry]: (input) =>
          workspaceFileSystem
            .renameEntry(input)
            .pipe(
              Effect.mapError((cause) =>
                explorerEntryRpcError(cause, "Failed to rename the entry"),
              ),
            ),
        [WS_METHODS.projectsRunDevServer]: (input) =>
          rpcEffect(devServerManager.run(input), "Failed to start dev server"),
        [WS_METHODS.projectsStopDevServer]: (input) =>
          rpcEffect(devServerManager.stop(input), "Failed to stop dev server"),
        [WS_METHODS.projectsListDevServers]: () =>
          rpcEffect(devServerManager.list, "Failed to list dev servers"),
        [WS_METHODS.subscribeProjectDevServerEvents]: (_, { clientId }) =>
          streamAdmission.guard(
            clientId,
            { key: "projects.dev-servers" },
            Stream.concat(
              Stream.fromEffect(
                devServerManager.list.pipe(
                  Effect.map(
                    (result): ProjectDevServerEvent => ({
                      type: "snapshot",
                      servers: result.servers,
                    }),
                  ),
                ),
              ),
              bufferLiveUiStream(devServerManager.stream, {
                label: "projects.dev-servers",
                onDroppedEvents: failLiveUiStreamForSnapshotResync,
              }),
            ),
          ),
        [WS_METHODS.projectsProvisionFromGitHub]: (input) =>
          bufferLiveUiStream(
            Stream.callback<GitHubProjectProvisionProgressEvent, WsRpcError>((queue) =>
              Effect.gen(function* () {
                const checkout = yield* githubProjectProvisioner.provisionCheckout(input, {
                  publish: (event) => Queue.offer(queue, event).pipe(Effect.asVoid),
                });
                let registrationCommitted = false;
                const registerCheckout = Effect.gen(function* () {
                  yield* Queue.offer(queue, {
                    operationId: input.operationId,
                    kind: "phase",
                    phase: "registering",
                    message: "Adding project to Saint",
                  });

                  const { command: normalizedCommand, prepareWorkspaceRoot } =
                    yield* normalizeDispatchCommand({
                      command: {
                        type: "project.create",
                        commandId: input.commandId,
                        projectId: input.projectId,
                        kind: "project",
                        title: path.basename(checkout.workspaceRoot),
                        workspaceRoot: checkout.workspaceRoot,
                        createWorkspaceRootIfMissing: false,
                        defaultModelSelection: input.defaultModelSelection,
                        spaceId: input.newProjectSpaceId,
                        createdAt: input.createdAt,
                      },
                    });
                  if (normalizedCommand.type !== "project.create") {
                    return yield* Effect.die(
                      new Error("GitHub project provisioning normalized an unexpected command"),
                    );
                  }

                  const existingProjectId = yield* findRegisteredProjectId(
                    normalizedCommand.workspaceRoot,
                  );
                  // Re-adding an existing checkout opens the existing project as-is. In
                  // particular, it must not silently move that project between Spaces;
                  // newProjectSpaceId applies only when project.create runs below.
                  const registration = existingProjectId
                    ? { projectId: existingProjectId, created: false }
                    : yield* dispatchOrchestrationCommand(normalizedCommand).pipe(
                        Effect.map(() => ({ projectId: input.projectId, created: true })),
                        Effect.catch((cause) =>
                          findRegisteredProjectId(normalizedCommand.workspaceRoot).pipe(
                            Effect.flatMap((racedProjectId) =>
                              racedProjectId
                                ? Effect.succeed({ projectId: racedProjectId, created: false })
                                : Effect.fail(cause),
                            ),
                          ),
                        ),
                      );
                  // This assignment is synchronous, so a pending interruption cannot run
                  // recovery between a successful dispatch and recording that fact.
                  registrationCommitted = true;
                  if (registration.created && prepareWorkspaceRoot) {
                    yield* prepareWorkspaceRoot;
                  }

                  return {
                    operationId: input.operationId,
                    repository: checkout.repository,
                    workspaceRoot: normalizedCommand.workspaceRoot,
                    projectId: registration.projectId,
                    checkout: checkout.checkout,
                  } as const;
                }).pipe(
                  Effect.onError(() =>
                    recoverUnregisteredGitHubCheckout({
                      checkout,
                      registrationCommitted,
                      moveWorkspaceRoot: (workspaceRoot, recoveryPath) =>
                        fileSystem.rename(workspaceRoot, recoveryPath),
                    }),
                  ),
                  // Promotion and registration form one critical section. If the client cancels
                  // after cloning, finish registration first so its workspace is never moved out
                  // from under a committed project. Recovery must share the same guarantee.
                  Effect.uninterruptible,
                );

                const result = yield* registerCheckout;
                yield* Queue.offer(queue, {
                  operationId: input.operationId,
                  kind: "completed",
                  result,
                });
                yield* Queue.end(queue);
              }).pipe(
                Effect.catch((cause) =>
                  Queue.fail(queue, toProjectProvisionRpcError(cause)).pipe(Effect.asVoid),
                ),
              ),
            ),
            { label: "projects.github-provision" },
          ),
        [WS_METHODS.studioListThreadOutputs]: (input) =>
          requireClientThread(input.threadId).pipe(
            Effect.andThen(
              rpcEffect(
                Effect.gen(function* () {
                  // Self-heal the container folder tree: an accepted create whose deferred scaffold
                  // failed (crash, transient FS error) must not leave the workspace without its Outbox
                  // forever. mkdir -p is idempotent and cheap, and this endpoint only fires while
                  // a group/studio chat's environment panel is actually open. Failures degrade to the
                  // empty-list behavior.
                  yield* prepareStudioWorkspaceRoot(config.studioWorkspaceRoot).pipe(
                    Effect.catch(() => Effect.void),
                  );
                  // Checkpoints cover Git workspaces; file-change activities preserve the same
                  // attribution in the default non-Git container root. Unknown/non-container ids
                  // stay empty.
                  const context = yield* projectionReadModelQuery.getThreadCheckpointContext(
                    input.threadId,
                    { includeFileChangeActivityPayloads: true },
                  );
                  if (Option.isNone(context) || !isGroupContainerKind(context.value.projectKind)) {
                    return { entries: [] };
                  }
                  const workspaceCwd = resolveThreadWorkspaceCwd({
                    thread: {
                      projectId: context.value.projectId,
                      envMode: context.value.envMode,
                      worktreePath: context.value.worktreePath,
                      workingDirectory: context.value.workingDirectory,
                    },
                    projects: [
                      {
                        id: context.value.projectId,
                        kind: context.value.projectKind,
                        workspaceRoot: context.value.workspaceRoot,
                      },
                    ],
                  });
                  if (!workspaceCwd) {
                    return { entries: [] };
                  }
                  return yield* listStudioThreadOutputs({
                    workspaceRoot: workspaceCwd,
                    checkpoints: context.value.checkpoints,
                    ...(context.value.fileChangeActivityPayloads
                      ? { fileChangeActivityPayloads: context.value.fileChangeActivityPayloads }
                      : {}),
                  });
                }),
                "Failed to list studio thread outputs",
              ),
            ),
          ),
        [WS_METHODS.filesystemBrowse]: (input) =>
          rpcEffect(workspaceEntries.browse(input), "Failed to browse filesystem"),
        [WS_METHODS.shellOpenInEditor]: (input) =>
          rpcEffect(
            requireWsOwnerSession.pipe(Effect.andThen(() => open.openInEditor(input))),
            "Failed to open editor",
          ),

        [WS_METHODS.gitGithubRepository]: (input) =>
          rpcEffect(resolveGitHubRepository(git, input.cwd), "Failed to resolve GitHub repository"),
        [WS_METHODS.gitStatus]: (input) =>
          rpcEffect(gitStatusBroadcaster.getStatus(input), "Failed to read git status"),
        [WS_METHODS.gitReadWorkingTreeDiff]: (input) =>
          rpcEffect(gitManager.readWorkingTreeDiff(input), "Failed to read working tree diff"),
        [WS_METHODS.gitBlameLine]: (input) =>
          rpcEffect(gitManager.blameLine(input), "Failed to read git blame"),
        [WS_METHODS.gitReadFileAtRev]: (input) =>
          rpcEffect(gitManager.readFileAtRev(input), "Failed to read file at revision"),
        [WS_METHODS.gitWorkingTreeDiffStats]: (input) =>
          rpcEffect(
            gitManager.readWorkingTreeDiffStats(input),
            "Failed to read working tree diff stats",
          ),
        [WS_METHODS.gitSummarizeDiff]: (input) =>
          rpcEffect(
            Effect.gen(function* () {
              const settings = yield* serverSettings.getSettings;
              const routing = resolveTextGenerationRouting(settings, input);
              return yield* gitManager.summarizeDiff({
                ...input,
                ...(routing.modelSelection
                  ? { textGenerationModelSelection: routing.modelSelection }
                  : {}),
                ...(routing.providerOptions ? { providerOptions: routing.providerOptions } : {}),
              });
            }),
            "Failed to summarize diff",
          ),
        [WS_METHODS.gitPull]: (input) =>
          rpcEffect(
            refreshGitStatusAfter(
              input.cwd,
              git.withMutation(input.cwd, git.pullCurrentBranch(input.cwd)),
            ),
            "Failed to pull branch",
          ),
        [WS_METHODS.gitRunStackedAction]: runGitAction,
        // Summary lookups gate cache misses inside GitHubCli so fresh badge data stays available.
        [WS_METHODS.gitResolvePullRequest]: (input) =>
          rpcEffect(
            gitManager.resolvePullRequest(input, { background: true }),
            "Failed to resolve pull request",
          ),
        // Uncached snapshot polling shares the inbox read queue and rate-limit pause.
        [WS_METHODS.gitPullRequestSnapshot]: (input) =>
          rpcEffect(
            github.withRead(gitManager.pullRequestSnapshot(input)),
            "Failed to load pull request checks and comments",
          ),
        [WS_METHODS.gitPreparePullRequestThread]: (input) =>
          rpcEffect(
            refreshGitStatusAfter(input.cwd, gitManager.preparePullRequestThread(input)),
            "Failed to prepare pull request thread",
          ),
        [WS_METHODS.gitLabAuthStatus]: () =>
          rpcEffect(
            Effect.gen(function* () {
              const scope = yield* CurrentClientScope;
              return yield* Effect.promise(() => defaultGitLabLoginSessionStore.getStatus(scope));
            }),
            "Failed to read GitLab login status",
          ),
        [WS_METHODS.gitLabAuthStartLogin]: (input) =>
          rpcEffect(
            Effect.gen(function* () {
              const scope = yield* CurrentClientScope;
              return yield* Effect.promise(() =>
                defaultGitLabLoginSessionStore.startLogin(scope, {
                  gitlabUrl: input.gitlabUrl ?? null,
                }),
              );
            }),
            "Failed to start GitLab login",
          ),
        [WS_METHODS.gitLabAuthCancelLogin]: () =>
          rpcEffect(
            Effect.gen(function* () {
              const scope = yield* CurrentClientScope;
              return yield* Effect.promise(() => defaultGitLabLoginSessionStore.cancelLogin(scope));
            }),
            "Failed to cancel GitLab login",
          ),
        [WS_METHODS.gitLabAuthLogout]: () =>
          rpcEffect(
            Effect.gen(function* () {
              const scope = yield* CurrentClientScope;
              return yield* Effect.promise(() => defaultGitLabLoginSessionStore.logout(scope));
            }),
            "Failed to log out of GitLab",
          ),
        [WS_METHODS.subscribeGitLabAuthEvents]: (_, { clientId }) =>
          streamAdmission.guard(
            clientId,
            { key: "gitLabAuth.events" },
            Effect.flatMap(CurrentClientScope.asEffect(), (scope) =>
              Effect.succeed(
                Stream.callback<GitLabAuthEvent>((queue) =>
                  Effect.gen(function* () {
                    const unsubscribe = defaultGitLabLoginSessionStore.subscribe(scope, (event) => {
                      Effect.runFork(Queue.offer(queue, event).pipe(Effect.asVoid));
                    });
                    yield* Effect.addFinalizer(() => Effect.sync(unsubscribe));
                  }),
                ),
              ),
            ).pipe(Stream.unwrap),
          ),
        [WS_METHODS.githubInboxList]: (input) =>
          pullRequestsEffect(
            githubInbox.list(input).pipe(
              Effect.flatMap((result) =>
                Effect.map(clientView, (view) =>
                  view === null
                    ? result
                    : {
                        ...result,
                        items: result.items.filter((item) => view.ownsProject(item.projectId)),
                        errors: result.errors.filter((error) => view.ownsProject(error.projectId)),
                        repositoryBatches: result.repositoryBatches.flatMap((batch) => {
                          const projectIds = batch.projectIds.filter((id) => view.ownsProject(id));
                          return projectIds.length > 0 ? [{ ...batch, projectIds }] : [];
                        }),
                      },
                ),
              ),
            ),
            "Failed to load GitHub pull requests and issues",
          ),
        [WS_METHODS.githubInboxIssueDetail]: (input) =>
          pullRequestsEffect(
            requireClientProject(input.projectId).pipe(
              Effect.andThen(githubInbox.issueDetail(input)),
            ),
            "Failed to load issue",
          ),
        [WS_METHODS.githubInboxIssueComment]: (input) =>
          pullRequestsEffect(
            requireClientProject(input.projectId).pipe(
              Effect.andThen(githubInbox.issueComment(input)),
            ),
            "Could not post the comment",
          ),
        [WS_METHODS.pullRequestsDetail]: (input) =>
          pullRequestsEffect(
            requireClientProject(input.projectId).pipe(Effect.andThen(pullRequests.detail(input))),
            "Failed to load pull request",
          ),
        [WS_METHODS.pullRequestsDiff]: (input) =>
          pullRequestsEffect(
            requireClientProject(input.projectId).pipe(Effect.andThen(pullRequests.diff(input))),
            "Failed to load pull request diff",
          ),
        [WS_METHODS.pullRequestsAction]: (input) =>
          pullRequestsEffect(
            requireClientProject(input.projectId).pipe(Effect.andThen(pullRequests.action(input))),
            "Pull request action failed",
          ),
        [WS_METHODS.pullRequestsComment]: (input) =>
          pullRequestsEffect(
            requireClientProject(input.projectId).pipe(Effect.andThen(pullRequests.comment(input))),
            "Could not post the comment",
          ),
        [WS_METHODS.pullRequestsSetPinned]: (input) =>
          rpcEffect(
            requireClientProject(input.projectId).pipe(
              Effect.andThen(pullRequests.setPinned(input)),
            ),
            "Failed to update pull request pin",
          ),
        [WS_METHODS.pullRequestsGetAutoFix]: (input) =>
          rpcEffect(
            requireClientThread(input.threadId).pipe(Effect.andThen(pullRequestAutoFix.get(input))),
            "Failed to read Auto-fix CI",
          ),
        [WS_METHODS.pullRequestsSetAutoFix]: (input) =>
          rpcEffect(
            requireClientThread(input.threadId).pipe(Effect.andThen(pullRequestAutoFix.set(input))),
            "Failed to update Auto-fix CI",
          ),
        [WS_METHODS.flowList]: (input) =>
          rpcEffect(
            flowRpc.list(input).pipe(
              Effect.flatMap((result) =>
                Effect.map(
                  scopedList(result.runs, (run) => run.projectId),
                  (runs) => ({
                    ...result,
                    runs,
                  }),
                ),
              ),
            ),
            "Failed to list flows",
          ),
        [WS_METHODS.flowGet]: (input) =>
          rpcEffect(
            requireOwnFlow(input.flowId).pipe(Effect.andThen(flowRpc.get(input))),
            "Failed to read the flow",
          ),
        [WS_METHODS.flowStart]: (input) =>
          rpcEffect(
            requireClientProject(input.projectId).pipe(Effect.andThen(flowRpc.start(input))),
            "Failed to start the flow",
          ),
        [WS_METHODS.flowAction]: (input) =>
          rpcEffect(
            requireOwnFlow(input.flowId).pipe(Effect.andThen(flowRpc.action(input))),
            "Failed to update the flow",
          ),
        [WS_METHODS.flowKillAll]: () =>
          rpcEffect(
            refuseSharedForClient.pipe(Effect.andThen(flowRpc.killAll())),
            "Failed to stop the flows",
          ),
        [WS_METHODS.flowTemplates]: () =>
          rpcEffect(flowRpc.templates(), "Failed to list templates"),
        [WS_METHODS.flowSaveSpec]: (input) =>
          rpcEffect(
            requireClientProject(input.projectId).pipe(Effect.andThen(flowRpc.saveSpec(input))),
            "Failed to save the flow",
          ),
        [WS_METHODS.flowSpecs]: (input) =>
          rpcEffect(
            requireClientProject(input.projectId).pipe(Effect.andThen(flowRpc.specs(input))),
            "Failed to list the project's flows",
          ),
        [WS_METHODS.ledgerList]: (input) =>
          rpcEffect(
            requireOwnFlow(input.flowId).pipe(Effect.andThen(flowRpc.ledgerList(input))),
            "Failed to read the ledger",
          ),
        [WS_METHODS.ledgerVerify]: () =>
          rpcEffect(
            refuseSharedForClient.pipe(Effect.andThen(flowRpc.ledgerVerify())),
            "Failed to verify the ledger",
          ),
        [WS_METHODS.ledgerExport]: () =>
          rpcEffect(
            refuseSharedForClient.pipe(Effect.andThen(flowRpc.ledgerExport())),
            "Failed to export the ledger",
          ),
        [WS_METHODS.ledgerHandle]: (input) =>
          rpcEffect(flowRpc.ledgerHandle(input), "Failed to read the handle"),
        [WS_METHODS.sapList]: (input) =>
          rpcEffect(
            requireOwnFlow(input.flowId).pipe(Effect.andThen(sapBus.list(input.flowId))),
            "Failed to read the flow's messages",
          ),
        [WS_METHODS.cyberSecurityStatus]: (input) =>
          requireClientProject(input.projectId).pipe(
            Effect.andThen(
              rpcEffect(
                cyberSecurity.status(input.projectId),
                "Failed to read the security assessment",
              ),
            ),
          ),
        [WS_METHODS.cyberSecurityStart]: (input) =>
          requireClientProject(input.projectId).pipe(
            Effect.andThen(
              rpcEffect(
                cyberSecurity.start({ ...input, startedBy: "user" }),
                "Failed to start the security assessment",
              ),
            ),
          ),
        [WS_METHODS.cyberSecuritySetFindingStatus]: (input) =>
          requireClientProject(input.projectId).pipe(
            Effect.andThen(
              rpcEffect(cyberSecurity.setFindingStatus(input), "Failed to update the finding"),
            ),
          ),
        [WS_METHODS.economyStatus]: () =>
          rpcEffect(
            economy((service) => service.status()),
            "Failed to read host economy",
          ),
        [WS_METHODS.economyAgent]: (input) =>
          requireClientThread(input.threadId).pipe(
            Effect.andThen(
              rpcEffect(
                economy((service) => service.agent(input.threadId, input.action)),
                "Failed to change the agent",
              ),
            ),
          ),
        [WS_METHODS.economyUpdate]: (input) =>
          rpcEffect(
            requireWsOwnerSession.pipe(
              Effect.andThen(() => economy((service) => service.update(input))),
            ),
            "Failed to update host economy",
          ),
        [WS_METHODS.gitListBranches]: (input) =>
          rpcEffect(git.listBranches(input), "Failed to list branches"),
        [WS_METHODS.gitListRecentCommits]: (input) =>
          rpcEffect(git.listRecentCommits(input), "Failed to list recent commits"),
        [WS_METHODS.gitCreateWorktree]: (input) =>
          rpcEffect(
            refuseMultiFolderProjectWorktree(input.cwd).pipe(
              Effect.andThen(
                refreshGitStatusAfter(
                  input.cwd,
                  git.withMutation(input.cwd, git.createWorktree(input)),
                ),
              ),
            ),
            "Failed to create worktree",
          ),
        [WS_METHODS.gitCreateDetachedWorktree]: (input) =>
          bufferLiveUiStream(
            Stream.callback<GitWorktreeSetupProgressEvent, WsRpcError>((queue) => {
              const progressId = input.progressId ?? null;
              // The network fetch runs before the repository mutation guard is taken.
              const refreshBase = input.startFromUpstream
                ? git.refreshWorktreeBase(input)
                : Effect.void;
              return refuseMultiFolderProjectWorktree(input.cwd)
                .pipe(
                  Effect.andThen(refreshBase),
                  Effect.andThen(
                    refreshGitStatusAfter(
                      input.cwd,
                      git.withMutation(
                        input.cwd,
                        git.createDetachedWorktree(input, {
                          onPhase: (phase) =>
                            Queue.offer(queue, { kind: "phase_started", progressId, phase }).pipe(
                              Effect.asVoid,
                            ),
                        }),
                      ),
                    ),
                  ),
                )
                .pipe(
                  Effect.matchCauseEffect({
                    onFailure: (cause) =>
                      Queue.fail(queue, toWsRpcError(cause, "Failed to create detached worktree")),
                    onSuccess: (result) =>
                      Queue.offer(queue, { kind: "completed", progressId, result }).pipe(
                        Effect.andThen(Queue.end(queue)),
                        Effect.asVoid,
                      ),
                  }),
                );
            }),
            { label: "git.create-detached-worktree" },
          ),
        [WS_METHODS.gitRemoveWorktree]: (input) =>
          rpcEffect(
            refreshGitStatusAfter(
              input.cwd,
              git.withMutation(
                input.cwd,
                validateArchiveWorktreeRemoval(input).pipe(
                  Effect.andThen(
                    git.removeWorktree(
                      input.archiveCleanup
                        ? { ...input, force: false, reclaimTemporaryBranch: false }
                        : input,
                    ),
                  ),
                  // Automatic archive cleanup preserves recovery data; an
                  // explicit removal discards snapshots and empty directories.
                  Effect.tap(() =>
                    isManagedWorktreePathCanonical({
                      worktreesDir: config.worktreesDir,
                      worktreePath: input.path,
                    }).pipe(
                      Effect.flatMap((managed) =>
                        !managed
                          ? Effect.void
                          : input.archiveCleanup
                            ? discardEmptyManagedWorktreeParent({
                                worktreesDir: config.worktreesDir,
                                worktreePath: input.path,
                              })
                            : discardManagedWorktreeResidue({
                                worktreesDir: config.worktreesDir,
                                snapshotsDir: managedWorktreeSnapshotsDir(config.homeDir),
                                worktreePath: input.path,
                              }),
                      ),
                      Effect.catch(() => Effect.void),
                    ),
                  ),
                ),
              ),
            ),
            "Failed to remove worktree",
          ),
        [WS_METHODS.gitCreateBranch]: (input) =>
          rpcEffect(
            refreshGitStatusAfter(input.cwd, git.withMutation(input.cwd, git.createBranch(input))),
            "Failed to create branch",
          ),
        [WS_METHODS.gitCheckout]: (input) =>
          rpcEffect(
            refreshGitStatusAfter(
              input.cwd,
              git.withMutation(input.cwd, Effect.scoped(git.checkoutBranch(input))),
            ),
            "Failed to checkout branch",
          ),
        [WS_METHODS.gitStashAndCheckout]: (input) =>
          rpcEffect(
            refreshGitStatusAfter(
              input.cwd,
              git.withMutation(input.cwd, Effect.scoped(git.stashAndCheckout(input))),
            ),
            "Failed to stash and checkout",
          ),
        [WS_METHODS.gitStashDrop]: (input) =>
          rpcEffect(
            refreshGitStatusAfter(input.cwd, git.withMutation(input.cwd, git.stashDrop(input))),
            "Failed to drop stash",
          ),
        [WS_METHODS.gitStashInfo]: (input) =>
          rpcEffect(git.stashInfo(input), "Failed to read stash"),
        [WS_METHODS.gitRemoveIndexLock]: (input) =>
          rpcEffect(
            git.withMutation(input.cwd, git.removeIndexLock(input)),
            "Failed to remove Git index lock",
          ),
        [WS_METHODS.gitInit]: (input) =>
          rpcEffect(
            refreshGitStatusAfter(input.cwd, git.withMutation(input.cwd, git.initRepo(input))),
            "Failed to initialize repository",
          ),
        [WS_METHODS.gitStageFiles]: (input) =>
          rpcEffect(
            refreshGitStatusAfter(
              input.cwd,
              git.withMutation(input.cwd, git.stageFiles(input.cwd, input.paths)),
            ).pipe(Effect.as({ ok: true })),
            "Failed to stage files",
          ),
        [WS_METHODS.gitUnstageFiles]: (input) =>
          rpcEffect(
            refreshGitStatusAfter(
              input.cwd,
              git.withMutation(input.cwd, git.unstageFiles(input.cwd, input.paths)),
            ).pipe(Effect.as({ ok: true })),
            "Failed to unstage files",
          ),
        [WS_METHODS.gitHandoffThread]: (input) =>
          requireClientThread(input.threadId).pipe(
            Effect.andThen(
              rpcEffect(
                Effect.gen(function* () {
                  const { commandId, threadId, ...gitInput } = input;
                  const operation = yield* beginGitHandoff(input);
                  if (operation.phase === "pending" || operation.phase === "uncertain") {
                    return yield* new WsRpcError({
                      message:
                        operation.phase === "pending"
                          ? "This Git handoff is already running."
                          : "This Git handoff was interrupted before its filesystem result became durable; inspect the repository before retrying.",
                    });
                  }
                  if (operation.phase === "completed") return operation.result;

                  const result =
                    operation.phase === "git_applied"
                      ? operation.result
                      : yield* refreshGitStatusAfter(
                          input.cwd,
                          gitManager.handoffThread(gitInput).pipe(
                            Effect.catch((error) =>
                              discardPendingGitHandoff(commandId).pipe(
                                Effect.catch(() => Effect.void),
                                Effect.andThen(Effect.fail(error)),
                              ),
                            ),
                          ),
                        ).pipe(
                          Effect.tap((gitResult) => recordGitHandoffResult(commandId, gitResult)),
                        );
                  yield* dispatchOrchestrationCommand(
                    gitHandoffMetadataCommand({ commandId, threadId }, result),
                  );
                  yield* completeGitHandoff(commandId);
                  return result;
                }),
                "Failed to hand off thread",
              ),
            ),
          ),
        [WS_METHODS.terminalOpen]: (input) =>
          rpcEffect(
            requireClientTerminal(input.threadId).pipe(
              Effect.andThen(
                resetTerminalTitleBuffer(input.threadId, input.terminalId ?? DEFAULT_TERMINAL_ID),
              ),
              Effect.andThen(rememberTerminalOpener(input.threadId)),
              Effect.andThen(
                Effect.gen(function* () {
                  const scope = yield* CurrentClientScope;
                  // Ensure the loopback dynamic GitLab shim is initialized before spawning any
                  // terminal so even terminals opened prior to signing in auto-reload renewed
                  // GitLab tokens live without restarting.
                  yield* Effect.promise(() =>
                    defaultGitLabLoginSessionStore.ensureShimReady().catch(() => null),
                  );
                  const gitLabEnv = getActiveGitLabLoginEnv(scope);
                  const shimEnv = getActiveGitLabShimEnv(
                    scope,
                    input.env?.PATH ?? process.env.PATH,
                  );
                  const merged = { ...gitLabEnv, ...input.env, ...shimEnv };
                  const env = Object.keys(merged).length > 0 ? merged : input.env;
                  return yield* terminalManager.open(env ? { ...input, env } : input);
                }),
              ),
            ),
            "Failed to open terminal",
          ),
        [WS_METHODS.terminalWrite]: (input) =>
          rpcEffect(
            requireClientTerminal(input.threadId).pipe(
              Effect.andThen(terminalManager.write(input)),
              Effect.tap(() =>
                maybeAutoRenameTerminalThread({
                  threadId: input.threadId,
                  terminalId: input.terminalId ?? DEFAULT_TERMINAL_ID,
                  data: input.data,
                }).pipe(Effect.catch(() => Effect.void)),
              ),
            ),
            "Failed to write terminal",
          ),
        [WS_METHODS.terminalAckOutput]: (input) =>
          rpcEffect(
            requireClientTerminal(input.threadId).pipe(
              Effect.andThen(terminalManager.ackOutput(input)),
            ),
            "Failed to acknowledge terminal output",
          ),
        [WS_METHODS.terminalResize]: (input) =>
          rpcEffect(
            requireClientTerminal(input.threadId).pipe(
              Effect.andThen(terminalManager.resize(input)),
            ),
            "Failed to resize terminal",
          ),
        [WS_METHODS.terminalClear]: (input) =>
          rpcEffect(
            requireClientTerminal(input.threadId).pipe(
              Effect.andThen(terminalManager.clear(input)),
            ),
            "Failed to clear terminal",
          ),
        [WS_METHODS.terminalRestart]: (input) =>
          rpcEffect(
            requireClientTerminal(input.threadId).pipe(
              Effect.andThen(
                resetTerminalTitleBuffer(input.threadId, input.terminalId ?? DEFAULT_TERMINAL_ID),
              ),
              Effect.andThen(rememberTerminalOpener(input.threadId)),
              Effect.andThen(
                Effect.gen(function* () {
                  const scope = yield* CurrentClientScope;
                  // Ensure the loopback dynamic GitLab shim is initialized before spawning any
                  // terminal so even terminals opened prior to signing in auto-reload renewed
                  // GitLab tokens live without restarting.
                  yield* Effect.promise(() =>
                    defaultGitLabLoginSessionStore.ensureShimReady().catch(() => null),
                  );
                  const gitLabEnv = getActiveGitLabLoginEnv(scope);
                  const shimEnv = getActiveGitLabShimEnv(
                    scope,
                    input.env?.PATH ?? process.env.PATH,
                  );
                  const merged = { ...gitLabEnv, ...input.env, ...shimEnv };
                  const env = Object.keys(merged).length > 0 ? merged : input.env;
                  return yield* terminalManager.restart(env ? { ...input, env } : input);
                }),
              ),
            ),
            "Failed to restart terminal",
          ),
        [WS_METHODS.terminalClose]: (input) =>
          rpcEffect(
            requireClientTerminal(input.threadId).pipe(
              Effect.andThen(resetTerminalTitleBuffer(input.threadId, input.terminalId ?? null)),
              Effect.andThen(terminalManager.close(input)),
            ),
            "Failed to close terminal",
          ),
        [WS_METHODS.subscribeTerminalEvents]: (_, { clientId }) =>
          // Terminal output is an ordered byte stream with renderer ACK accounting.
          // Keep this lossless: dropping chunks would create holes until reattach.
          streamAdmission.guard(
            clientId,
            { key: "terminal.events" },
            scopeStream(
              Stream.callback<TerminalEvent>((queue) =>
                Effect.gen(function* () {
                  const unsubscribe = yield* terminalManager.subscribe((event) => {
                    Effect.runFork(Queue.offer(queue, event).pipe(Effect.asVoid));
                  });
                  yield* Effect.addFinalizer(() => Effect.sync(unsubscribe));
                }),
              ),
              (view, event) =>
                terminalOwnerFor(view, event.threadId) === view.scope
                  ? Option.some(event)
                  : Option.none(),
            ),
          ),

        [WS_METHODS.serverGetRuntimeStatus]: () =>
          rpcEffect(readEventLoopStatus, "Failed to read runtime status"),
        [WS_METHODS.serverGetConfig]: () =>
          rpcEffect(loadServerConfig, "Failed to load server config"),
        [WS_METHODS.serverGetEnvironment]: () =>
          rpcEffect(serverEnvironment.getDescriptor, "Failed to load server environment"),
        [WS_METHODS.serverGetSettings]: () =>
          rpcEffect(serverSettings.getSettingsView, "Failed to load server settings"),
        [WS_METHODS.serverUpdateSettings]: (input) =>
          rpcEffect(
            requireWsOwnerSession.pipe(
              Effect.andThen(() => serverSettings.updateSettingsView(input)),
            ),
            "Failed to update server settings",
          ),
        [WS_METHODS.serverRefreshProviders]: () =>
          rpcEffect(
            providerHealth.refresh.pipe(Effect.map((providers) => ({ providers }))),
            "Failed to refresh providers",
          ),
        [WS_METHODS.serverUpdateProvider]: (input) =>
          requireWsOwnerSession.pipe(
            Effect.mapError(
              (error) =>
                new ServerProviderUpdateError({
                  provider: input.provider,
                  ...(input.instanceId ? { instanceId: input.instanceId } : {}),
                  reason: error.message,
                }),
            ),
            Effect.andThen(() => providerHealth.updateProvider(input)),
          ),
        [WS_METHODS.serverListExternalMcpIntegrations]: () =>
          rpcEffect(
            requireOwner.pipe(Effect.andThen(externalMcp.listIntegrations())),
            "Failed to list external MCP integrations",
          ),
        [WS_METHODS.serverCreateExternalMcpIntegration]: (input) =>
          rpcEffect(
            requireOwner.pipe(Effect.andThen(externalMcp.createIntegration(input))),
            "Failed to create external MCP integration",
          ),
        [WS_METHODS.serverRevokeExternalMcpIntegration]: (input) =>
          rpcEffect(
            requireOwner.pipe(
              Effect.andThen(externalMcp.revokeIntegration(input.integrationId)),
              Effect.map((revoked) => ({ revoked })),
            ),
            "Failed to revoke external MCP integration",
          ),
        [WS_METHODS.serverRefreshExternalMcpPairing]: (input) =>
          rpcEffect(
            requireOwner.pipe(Effect.andThen(externalMcp.refreshPairing(input))),
            "Failed to refresh external MCP pairing",
          ),
        [WS_METHODS.serverListMcpConnectors]: () =>
          connectorRpc(mcpConnectors.list(), "Failed to list connectors"),
        [WS_METHODS.serverConnectMcpConnector]: (input) =>
          connectorRpc(mcpConnectors.connect(input), "Failed to connect"),
        [WS_METHODS.serverGetMcpConnectorSetup]: () =>
          connectorRpc(mcpConnectors.setup(), "Failed to read connector setup"),
        [WS_METHODS.serverDisconnectMcpConnector]: (input) =>
          connectorRpc(
            mcpConnectors
              .disconnect(input.connectorId)
              .pipe(Effect.map((disconnected) => ({ disconnected }))),
            "Failed to disconnect",
          ),
        [WS_METHODS.serverListWorktrees]: () =>
          rpcEffect(
            pruneManagedWorktrees.pipe(Effect.map((worktrees) => ({ worktrees }))),
            "Failed to list managed worktrees",
          ),
        [WS_METHODS.serverListLocalServers]: () =>
          rpcEffect(
            Effect.promise(() => listLocalServers()),
            "Failed to list local servers",
          ),
        [WS_METHODS.serverStopLocalServer]: (input) =>
          rpcEffect(
            requireWsOwnerSession.pipe(
              Effect.andThen(() => stopLocalServerAndTrackedProjectRun(input)),
            ),
            "Failed to stop local server",
          ),
        [WS_METHODS.statsGetProfileStats]: (input) =>
          rpcEffect(profileStatsQuery.getProfileStats(input), "Failed to load profile stats"),
        [WS_METHODS.statsGetProfileTokenStats]: (input) =>
          rpcEffect(
            profileStatsQuery.getProfileTokenStats(input),
            "Failed to load profile token stats",
          ),
        [WS_METHODS.statsGetRecap]: (input) =>
          rpcEffect(recapStatsQuery.getRecap(input), "Failed to load the recap"),
        [WS_METHODS.statsGetProviderContributions]: (input) =>
          rpcEffect(
            providerContributionsQuery.getProviderContributions(input),
            "Failed to load usage contributions",
          ),
        [WS_METHODS.serverGetProviderUsageSnapshot]: (input) =>
          rpcEffect(getProviderUsageSnapshot(input), "Failed to load provider usage"),
        [WS_METHODS.serverListProviderUsage]: (input) =>
          rpcEffect(listProviderUsage(input), "Failed to load provider usage"),
        [WS_METHODS.serverConsumeCodexResetCredit]: (input) =>
          rpcEffect(consumeCodexResetCreditEffect(input), "Failed to use Codex reset"),
        [WS_METHODS.serverGetDiagnostics]: () =>
          requireWsOwnerSession.pipe(
            Effect.andThen(
              rpcEffect(
                Effect.gen(function* () {
                  const [projection, fullChildProcesses] = yield* Effect.all([
                    projectionReadModelQuery.getCounts(),
                    Effect.promise(() => readDescendantProcesses(process.pid)),
                  ]);
                  const memory = process.memoryUsage();
                  const diagnostics: ServerDiagnosticsResult = {
                    generatedAt: new Date().toISOString(),
                    process: {
                      pid: process.pid,
                      uptimeSeconds: Math.max(0, Math.round(process.uptime())),
                      memory: {
                        rssBytes: Math.max(0, Math.round(memory.rss)),
                        heapTotalBytes: Math.max(0, Math.round(memory.heapTotal)),
                        heapUsedBytes: Math.max(0, Math.round(memory.heapUsed)),
                        externalBytes: Math.max(0, Math.round(memory.external)),
                        arrayBuffersBytes: Math.max(0, Math.round(memory.arrayBuffers)),
                      },
                    },
                    childProcesses: fullChildProcesses.slice(0, MAX_DIAGNOSTIC_CHILD_PROCESSES),
                    childProcessTotalCount: fullChildProcesses.length,
                    childProcessTotalRssBytes: fullChildProcesses.reduce(
                      (total, processRow) => total + processRow.rssBytes,
                      0,
                    ),
                    projection,
                  };
                  return diagnostics;
                }),
                "Failed to load server diagnostics",
              ),
            ),
          ),
        [WS_METHODS.serverReadThreadDiagnostics]: (input) =>
          requireWsOwnerSession.pipe(
            Effect.andThen(
              rpcEffect(readOwnerThreadDiagnostics(input), "Failed to read thread diagnostics"),
            ),
          ),
        [WS_METHODS.serverPrewarmVoice]: (input) =>
          rpcEffect(
            Effect.gen(function* () {
              const settings = yield* serverSettings.getSettings;
              const instance = resolveProviderInstance(settings, {
                provider: input.provider,
                ...(input.providerInstanceId ? { instanceId: input.providerInstanceId } : {}),
              });
              if (!instance || instance.driver !== input.provider || !instance.enabled) {
                return yield* Effect.fail(
                  new Error(
                    `Voice transcription provider instance '${input.providerInstanceId ?? input.provider}' is unavailable.`,
                  ),
                );
              }
              const adapter = yield* providerAdapterRegistry.getByProvider(instance.driver);
              if (!adapter.prewarmVoice) {
                return yield* Effect.fail(
                  new Error(`Voice transcription is unavailable for provider '${input.provider}'.`),
                );
              }
              const { providerOptions: _ignoredProviderOptions, ...prewarmInput } = input;
              void _ignoredProviderOptions;
              const providerOptions = providerStartOptionsFromInstance(instance);
              return yield* adapter.prewarmVoice({
                ...prewarmInput,
                providerInstanceId: instance.instanceId,
                ...(providerOptions ? { providerOptions } : {}),
              });
            }),
            "Voice transcription prewarm failed",
          ),
        [WS_METHODS.serverTranscribeVoice]: (input) =>
          rpcEffect(
            voiceUploadAdmissionGate.run(
              Effect.gen(function* () {
                const settings = yield* serverSettings.getSettings;
                const instance = resolveProviderInstance(settings, {
                  provider: input.provider,
                  ...(input.providerInstanceId ? { instanceId: input.providerInstanceId } : {}),
                });
                if (!instance || instance.driver !== input.provider || !instance.enabled) {
                  return yield* Effect.fail(
                    new Error(
                      `Voice transcription provider instance '${input.providerInstanceId ?? input.provider}' is unavailable.`,
                    ),
                  );
                }
                const adapter = yield* providerAdapterRegistry.getByProvider(instance.driver);
                if (!adapter.transcribeVoice) {
                  return yield* Effect.fail(
                    new Error(
                      `Voice transcription is unavailable for provider '${input.provider}'.`,
                    ),
                  );
                }
                const { providerOptions: _ignoredProviderOptions, ...transcriptionInput } = input;
                void _ignoredProviderOptions;
                const providerOptions = providerStartOptionsFromInstance(instance);
                return yield* adapter.transcribeVoice({
                  ...transcriptionInput,
                  providerInstanceId: instance.instanceId,
                  ...(providerOptions ? { providerOptions } : {}),
                });
              }),
            ),
            "Voice transcription failed",
          ),
        [WS_METHODS.serverGenerateThreadRecap]: (input) =>
          rpcEffect(
            Effect.gen(function* () {
              const settings = yield* serverSettings.getSettings;
              const routing = resolveTextGenerationRouting(settings, input);
              return yield* textGeneration.generateThreadRecap({
                cwd: input.cwd,
                newMaterial: input.newMaterial,
                ...(input.previousRecap ? { previousRecap: input.previousRecap } : {}),
                ...(input.currentState ? { currentState: input.currentState } : {}),
                ...(input.codexHomePath ? { codexHomePath: input.codexHomePath } : {}),
                model: routing.model,
                ...(routing.modelSelection ? { modelSelection: routing.modelSelection } : {}),
                ...(routing.providerOptions ? { providerOptions: routing.providerOptions } : {}),
              });
            }),
            "Failed to generate thread recap",
          ),
        [WS_METHODS.serverGenerateAutomationIntent]: (input) =>
          rpcEffect(
            Effect.gen(function* () {
              const settings = yield* serverSettings.getSettings;
              const routing = resolveTextGenerationRouting(settings, input);
              return yield* textGeneration.generateAutomationIntent({
                cwd: input.cwd,
                message: input.message,
                ...(input.defaultMode ? { defaultMode: input.defaultMode } : {}),
                nowIso: input.nowIso,
                ...(input.codexHomePath ? { codexHomePath: input.codexHomePath } : {}),
                model: routing.model,
                ...(routing.modelSelection ? { modelSelection: routing.modelSelection } : {}),
                ...(routing.providerOptions ? { providerOptions: routing.providerOptions } : {}),
              });
            }),
            "Failed to generate automation intent",
          ),
        [WS_METHODS.serverUpsertKeybinding]: (input) =>
          rpcEffect(
            requireWsOwnerSession.pipe(
              Effect.andThen(() =>
                keybindings.upsertKeybindingRule(input.rule, input.replacing).pipe(
                  Effect.map((keybindingsConfig) => ({
                    keybindings: keybindingsConfig,
                    issues: [],
                  })),
                ),
              ),
            ),
            "Failed to update keybinding",
          ),
        [WS_METHODS.serverEditKeybindings]: (input) =>
          rpcEffect(
            requireWsOwnerSession.pipe(
              Effect.andThen(() =>
                keybindings.editKeybindings(input.edits).pipe(
                  Effect.map((keybindingsConfig) => ({
                    keybindings: keybindingsConfig,
                    issues: [],
                  })),
                ),
              ),
            ),
            "Failed to update keybindings",
          ),
        [WS_METHODS.subscribeServerLifecycle]: (_, { clientId }) =>
          streamAdmission.guard(
            clientId,
            { key: "server.lifecycle" },
            Stream.concat(
              Stream.fromEffect(
                lifecycleEvents.snapshot.pipe(
                  Effect.map((snapshot) =>
                    Array.from(snapshot.events).toSorted(
                      (left, right) => left.sequence - right.sequence,
                    ),
                  ),
                ),
              ).pipe(Stream.flatMap(Stream.fromIterable)),
              bufferLiveUiStream(lifecycleEvents.stream, {
                label: "server.lifecycle",
                onDroppedEvents: failLiveUiStreamForSnapshotResync,
              }),
            ).pipe(
              Stream.map(
                (event): ServerLifecycleStreamEvent =>
                  event.type === "welcome"
                    ? { type: "welcome", payload: event.payload }
                    : event.type === "ready"
                      ? { type: "ready", payload: event.payload }
                      : { type: "maintenance", payload: event.payload },
              ),
            ),
          ),
        [WS_METHODS.subscribeServerConfig]: (_, { clientId }) =>
          streamAdmission.guard(
            clientId,
            { key: "server.config" },
            Stream.concat(
              Stream.fromEffect(
                loadServerConfig.pipe(
                  Effect.map(
                    (config): ServerConfigStreamEvent => ({
                      type: "snapshot" as const,
                      config,
                    }),
                  ),
                ),
              ),
              Stream.merge(
                bufferLiveUiStream(keybindings.streamChanges, {
                  label: "server.keybindings",
                  onDroppedEvents: failLiveUiStreamForSnapshotResync,
                }).pipe(
                  Stream.map((event) => ({
                    type: "configUpdated" as const,
                    payload: { issues: event.issues, providers: [] },
                  })),
                ),
                Stream.merge(
                  bufferLiveUiStream(providerHealth.streamChanges, {
                    label: "server.provider-statuses",
                    onDroppedEvents: failLiveUiStreamForSnapshotResync,
                  }).pipe(
                    Stream.map((providers) => ({
                      type: "providerStatuses" as const,
                      payload: { providers },
                    })),
                  ),
                  bufferLiveUiStream(serverSettings.streamViews, {
                    label: "server.settings",
                    onDroppedEvents: failLiveUiStreamForSnapshotResync,
                  }).pipe(
                    Stream.map((settings) => ({
                      type: "settingsUpdated" as const,
                      payload: { settings },
                    })),
                  ),
                ),
              ),
            ).pipe(Stream.mapError((cause) => toWsRpcError(cause, "Server config stream failed"))),
          ),
        [WS_METHODS.subscribeServerProviderStatuses]: (_, { clientId }) =>
          streamAdmission.guard(
            clientId,
            { key: "server.provider-statuses" },
            Stream.concat(
              Stream.fromEffect(
                providerHealth.getStatuses.pipe(Effect.map((providers) => ({ providers }))),
              ),
              bufferLiveUiStream(providerHealth.streamChanges, {
                label: "server.provider-statuses",
                onDroppedEvents: failLiveUiStreamForSnapshotResync,
              }).pipe(Stream.map((providers) => ({ providers }))),
            ),
          ),
        [WS_METHODS.subscribeServerSettings]: (_, { clientId }) =>
          streamAdmission.guard(
            clientId,
            { key: "server.settings" },
            Stream.concat(
              Stream.fromEffect(
                serverSettings.getSettingsView.pipe(Effect.map((settings) => ({ settings }))),
              ),
              bufferLiveUiStream(serverSettings.streamViews, {
                label: "server.settings",
                onDroppedEvents: failLiveUiStreamForSnapshotResync,
              }).pipe(Stream.map((settings) => ({ settings }))),
            ).pipe(
              Stream.mapError((cause) => toWsRpcError(cause, "Server settings stream failed")),
            ),
          ),
        [WS_METHODS.subscribeServerKeepAwake]: (_, { clientId }) =>
          streamAdmission.guard(
            clientId,
            { key: "server.keep-awake" },
            Stream.concat(
              Stream.fromEffect(
                keepAwake.getState.pipe(Effect.map((state) => ({ keepAwake: state }))),
              ),
              bufferLiveUiStream(keepAwake.streamChanges, {
                label: "server.keep-awake",
                onDroppedEvents: failLiveUiStreamForSnapshotResync,
              }).pipe(Stream.map((state) => ({ keepAwake: state }))),
            ).pipe(
              Stream.mapError((cause) => toWsRpcError(cause, "Server keep-awake stream failed")),
            ),
          ),

        [WS_METHODS.providerGetComposerCapabilities]: (input) =>
          rpcEffect(
            providerDiscoveryService.getComposerCapabilities(input),
            "Failed to get composer capabilities",
          ),
        [WS_METHODS.providerCompactThread]: (input) =>
          requireClientThread(input.threadId).pipe(
            Effect.andThen(
              rpcEffect(providerService.compactThread(input), "Failed to compact thread"),
            ),
          ),
        [WS_METHODS.providerGetContextUsage]: (input) =>
          requireClientThread(input.threadId).pipe(
            Effect.andThen(
              rpcEffect(
                providerService.getContextUsage
                  ? providerService.getContextUsage(input)
                  : Effect.succeed({
                      supported: false,
                      live: false,
                      categories: [],
                      mcpTools: [],
                      deferredBuiltinTools: [],
                      systemTools: [],
                      systemPromptSections: [],
                      memoryFiles: [],
                      agents: [],
                    }),
                "Failed to inspect context usage",
              ),
            ),
          ),
        [WS_METHODS.providerGetMcpStatus]: (input) =>
          requireClientThread(input.threadId).pipe(
            Effect.andThen(
              rpcEffect(
                providerService.getMcpStatus
                  ? providerService.getMcpStatus(input)
                  : Effect.succeed({ supported: false, live: false, servers: [] }),
                "Failed to inspect MCP status",
              ),
            ),
          ),
        [WS_METHODS.providerListCommands]: (input) =>
          rpcEffect(providerDiscoveryService.listCommands(input), "Failed to list commands"),
        [WS_METHODS.providerListSkills]: (input) =>
          rpcEffect(providerDiscoveryService.listSkills(input), "Failed to list skills"),
        [WS_METHODS.providerListSkillsCatalog]: (input) =>
          rpcEffect(
            Effect.tryPromise(() =>
              discoverSkillsCatalog({
                cwd: input.cwd ?? null,
                homeDir: config.homeDir,
                saintBaseDir: config.baseDir,
                includeDuplicateOrigins: true,
              }),
            ).pipe(
              Effect.map((skills) => ({
                skills,
                saintSkillsDir: saintSkillsDir(config.baseDir),
              })),
            ),
            "Failed to list the skills catalog",
          ),
        [WS_METHODS.providerListPlugins]: (input) =>
          rpcEffect(providerDiscoveryService.listPlugins(input), "Failed to list plugins"),
        [WS_METHODS.providerReadPlugin]: (input) =>
          rpcEffect(providerDiscoveryService.readPlugin(input), "Failed to read plugin"),
        [WS_METHODS.providerListModels]: (input) =>
          rpcEffect(providerDiscoveryService.listModels(input), "Failed to list models"),
        [WS_METHODS.providerListAgents]: (input) =>
          rpcEffect(providerDiscoveryService.listAgents(input), "Failed to list agents"),
        [WS_METHODS.automationList]: (input) =>
          rpcEffect(
            automationService.list(input).pipe(Effect.flatMap(scopeAutomationList)),
            "Failed to list automations",
          ),
        [WS_METHODS.automationGetMemory]: ({ automationId }) =>
          rpcEffect(
            requireOwnAutomation(automationId).pipe(
              Effect.andThen(automationService.getMemory(automationId)),
            ),
            "Failed to load automation memory",
          ),
        [WS_METHODS.automationCreate]: (input) =>
          rpcEffect(
            requireClientProject(input.projectId).pipe(
              Effect.andThen(automationService.create(input)),
            ),
            "Failed to create automation",
          ),
        [WS_METHODS.automationUpdate]: (input) =>
          rpcEffect(
            requireOwnAutomation(input.id).pipe(
              Effect.andThen(requireClientProject(input.projectId)),
              Effect.andThen(automationService.update(input)),
            ),
            "Failed to update automation",
          ),
        [WS_METHODS.automationDelete]: (input) =>
          rpcEffect(
            requireOwnAutomation(input.id).pipe(Effect.andThen(automationService.delete(input))),
            "Failed to delete automation",
          ),
        [WS_METHODS.automationRunNow]: (input) =>
          rpcEffect(
            requireOwnAutomation(input.automationId).pipe(
              Effect.andThen(automationService.runNow(input)),
            ),
            "Failed to run automation",
          ),
        [WS_METHODS.automationCancelRun]: (input) =>
          rpcEffect(
            requireOwnAutomationRun(input.runId).pipe(
              Effect.andThen(automationService.cancelRun(input)),
            ),
            "Failed to cancel automation run",
          ),
        [WS_METHODS.automationMarkRunRead]: (input) =>
          rpcEffect(
            requireOwnAutomationRun(input.runId).pipe(
              Effect.andThen(automationService.markRunRead(input)),
            ),
            "Failed to update automation run",
          ),
        [WS_METHODS.automationArchiveRun]: (input) =>
          rpcEffect(
            requireOwnAutomationRun(input.runId).pipe(
              Effect.andThen(automationService.archiveRun(input)),
            ),
            "Failed to update automation run",
          ),
        [WS_METHODS.automationResolveProposal]: (input) =>
          rpcEffect(
            requireOwnAutomation(input.automationId).pipe(
              Effect.andThen(automationService.resolveProposal(input)),
            ),
            "Failed to resolve automation proposal",
          ),
        [WS_METHODS.projectAgentGetOverview]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.getOverview(input, { kind: "user" })),
            ),
            "Failed to load project overview",
          ),
        [WS_METHODS.projectAgentListSummaries]: (input) =>
          rpcEffect(
            projectAgentService.listSummaries(input, { kind: "user" }).pipe(
              Effect.flatMap((result) =>
                Effect.map(
                  scopedList(result.summaries, (summary) => summary.projectId),
                  (summaries) => ({
                    ...result,
                    summaries,
                  }),
                ),
              ),
            ),
            "Failed to list project agents",
          ),
        [WS_METHODS.projectAgentConfigure]: (input) =>
          // Library fields move real directories and remotes; only the owner
          // session may change them. Other configure fields stay user-level.
          (input.libraryPath !== undefined ||
          input.libraryRemoteUrl !== undefined ||
          input.libraryPushOnChange !== undefined
            ? requireWsOwnerSession
            : Effect.void
          ).pipe(
            Effect.andThen(
              rpcEffect(
                requireClientHub(input).pipe(
                  Effect.andThen(projectAgentService.configure(input, { kind: "user" })),
                ),
                "Failed to configure project coordinator",
              ),
            ),
          ),
        [WS_METHODS.projectAgentLinkProject]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.linkProject(input, { kind: "user" })),
            ),
            "Failed to link repository",
          ),
        [WS_METHODS.projectAgentUnlinkProject]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.unlinkProject(input, { kind: "user" })),
            ),
            "Failed to unlink repository",
          ),
        [WS_METHODS.projectAgentPauseGroup]: (input) =>
          requireWsOwnerSession.pipe(
            Effect.andThen(
              rpcEffect(
                requireClientHub(input).pipe(
                  Effect.andThen(projectAgentService.pauseGroup(input, { kind: "user" })),
                ),
                "Failed to pause hub",
              ),
            ),
          ),
        [WS_METHODS.projectAgentResumeGroup]: (input) =>
          requireWsOwnerSession.pipe(
            Effect.andThen(
              rpcEffect(
                requireClientHub(input).pipe(
                  Effect.andThen(projectAgentService.resumeGroup(input, { kind: "user" })),
                ),
                "Failed to resume hub",
              ),
            ),
          ),
        [WS_METHODS.projectAgentArchiveGroup]: (input) =>
          requireWsOwnerSession.pipe(
            Effect.andThen(
              rpcEffect(
                requireClientHub(input).pipe(
                  Effect.andThen(projectAgentService.archiveGroup(input, { kind: "user" })),
                ),
                "Failed to archive hub",
              ),
            ),
          ),
        [WS_METHODS.projectAgentUnarchiveGroup]: (input) =>
          requireWsOwnerSession.pipe(
            Effect.andThen(
              rpcEffect(
                requireClientHub(input).pipe(
                  Effect.andThen(projectAgentService.unarchiveGroup(input, { kind: "user" })),
                ),
                "Failed to unarchive hub",
              ),
            ),
          ),
        [WS_METHODS.projectAgentRestartCoordinator]: (input) =>
          requireWsOwnerSession.pipe(
            Effect.andThen(
              rpcEffect(
                requireClientHub(input).pipe(
                  Effect.andThen(projectAgentService.restartCoordinator(input, { kind: "user" })),
                ),
                "Failed to restart coordinator",
              ),
            ),
          ),
        [WS_METHODS.projectAgentDeleteGroup]: (input) =>
          requireWsOwnerSession.pipe(
            Effect.andThen(
              rpcEffect(
                requireClientHub(input).pipe(
                  Effect.andThen(projectAgentService.deleteGroup(input, { kind: "user" })),
                ),
                "Failed to delete hub",
              ),
            ),
          ),
        [WS_METHODS.projectAgentStartGoal]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.startGoal(input, { kind: "user" })),
            ),
            "Failed to start project goal",
          ),
        [WS_METHODS.projectAgentUpdateGoal]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.updateGoal(input, { kind: "user" })),
            ),
            "Failed to update project goal",
          ),
        [WS_METHODS.projectAgentPauseGoal]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.pauseGoal(input, { kind: "user" })),
            ),
            "Failed to pause project goal",
          ),
        [WS_METHODS.projectAgentResumeGoal]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.resumeGoal(input, { kind: "user" })),
            ),
            "Failed to resume project goal",
          ),
        [WS_METHODS.projectAgentStopGoal]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.stopGoal(input, { kind: "user" })),
            ),
            "Failed to stop project goal",
          ),
        [WS_METHODS.projectAgentListTasks]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.listTasks(input, { kind: "user" })),
            ),
            "Failed to list project tasks",
          ),
        [WS_METHODS.projectAgentCreateTask]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.createTask(input, { kind: "user" })),
            ),
            "Failed to create project task",
          ),
        [WS_METHODS.projectAgentUpdateTask]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.updateTask(input, { kind: "user" })),
            ),
            "Failed to update project task",
          ),
        [WS_METHODS.projectAgentListEvidence]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.listEvidence(input, { kind: "user" })),
            ),
            "Failed to list task evidence",
          ),
        [WS_METHODS.projectAgentListThreadIndex]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.listThreadIndex(input, { kind: "user" })),
            ),
            "Failed to list project threads",
          ),
        [WS_METHODS.projectAgentExcludeThread]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.excludeThread(input, { kind: "user" })),
            ),
            "Failed to update thread coverage",
          ),
        [WS_METHODS.projectAgentBackfillSummaries]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.backfillSummaries(input, { kind: "user" })),
            ),
            "Failed to backfill project summaries",
          ),
        [WS_METHODS.projectAgentListActivity]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.listActivity(input, { kind: "user" })),
            ),
            "Failed to list project activity",
          ),
        [WS_METHODS.projectAgentListDocuments]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.listDocuments(input, { kind: "user" })),
            ),
            "Failed to list project documents",
          ),
        [WS_METHODS.projectAgentReadDocument]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.readDocument(input, { kind: "user" })),
            ),
            "Failed to read project document",
          ),
        [WS_METHODS.projectAgentWriteDocument]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.writeDocument(input, { kind: "user" })),
            ),
            "Failed to write project document",
          ),
        [WS_METHODS.projectAgentExportDocuments]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.exportDocuments(input, { kind: "user" })),
            ),
            "Failed to export project documents",
          ),
        [WS_METHODS.projectAgentRefreshDigest]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.refreshDigest(input, { kind: "user" })),
            ),
            "Failed to refresh project digest",
          ),
        [WS_METHODS.projectAgentLibraryList]: (input) =>
          rpcEffect(
            withLibraryRootLock(
              input.projectId,
              Effect.gen(function* () {
                const { root, libraryIsManaged } = yield* resolveGroupLibrary(input.projectId);
                const entries = yield* withLibraryQueue(
                  root,
                  Effect.gen(function* () {
                    yield* ensureLibraryRepo(git, root, input.projectId, {
                      isManaged: libraryIsManaged,
                    });
                    return yield* listLibraryEntries(root, input.relativePath);
                  }),
                );
                return { root, entries };
              }),
            ),
            "Failed to list the hub library",
          ),
        [WS_METHODS.projectAgentLibraryMkdir]: (input) =>
          requireWsOwnerSession.pipe(
            Effect.andThen(
              rpcEffect(
                withLibraryRootLock(
                  input.projectId,
                  Effect.gen(function* () {
                    const { root, agentConfig, libraryIsManaged } = yield* resolveGroupLibrary(
                      input.projectId,
                    );
                    return yield* withLibraryQueue(
                      root,
                      Effect.gen(function* () {
                        yield* ensureLibraryRepo(git, root, input.projectId, {
                          isManaged: libraryIsManaged,
                        });
                        yield* createLibraryDirectory(root, input.relativePath);
                        const { commitSha } = yield* commitLibraryChange(
                          git,
                          root,
                          `Create ${input.relativePath}`,
                        );
                        yield* pushGroupLibraryInBackground(root, agentConfig);
                        return { commitSha };
                      }),
                    );
                  }),
                ),
                "Failed to create the library folder",
              ),
            ),
          ),
        [WS_METHODS.projectAgentLibraryRename]: (input) =>
          requireWsOwnerSession.pipe(
            Effect.andThen(
              rpcEffect(
                withLibraryRootLock(
                  input.projectId,
                  Effect.gen(function* () {
                    const { root, agentConfig, libraryIsManaged } = yield* resolveGroupLibrary(
                      input.projectId,
                    );
                    return yield* withLibraryQueue(
                      root,
                      Effect.gen(function* () {
                        yield* ensureLibraryRepo(git, root, input.projectId, {
                          isManaged: libraryIsManaged,
                        });
                        yield* renameLibraryEntry(root, input.from, input.to);
                        const { commitSha } = yield* commitLibraryChange(
                          git,
                          root,
                          `Rename ${input.from} to ${input.to}`,
                        );
                        yield* pushGroupLibraryInBackground(root, agentConfig);
                        return { commitSha };
                      }),
                    );
                  }),
                ),
                "Failed to rename the library entry",
              ),
            ),
          ),
        [WS_METHODS.projectAgentLibraryDelete]: (input) =>
          requireWsOwnerSession.pipe(
            Effect.andThen(
              rpcEffect(
                withLibraryRootLock(
                  input.projectId,
                  Effect.gen(function* () {
                    const { root, agentConfig, libraryIsManaged } = yield* resolveGroupLibrary(
                      input.projectId,
                    );
                    return yield* withLibraryQueue(
                      root,
                      Effect.gen(function* () {
                        yield* ensureLibraryRepo(git, root, input.projectId, {
                          isManaged: libraryIsManaged,
                        });
                        yield* deleteLibraryEntry(root, input.relativePath);
                        const { commitSha } = yield* commitLibraryChange(
                          git,
                          root,
                          `Delete ${input.relativePath}`,
                        );
                        yield* pushGroupLibraryInBackground(root, agentConfig);
                        return { commitSha };
                      }),
                    );
                  }),
                ),
                "Failed to delete the library entry",
              ),
            ),
          ),
        [WS_METHODS.projectAgentLibraryHistory]: (input) =>
          rpcEffect(
            withLibraryRootLock(
              input.projectId,
              Effect.gen(function* () {
                const { root, libraryIsManaged } = yield* resolveGroupLibrary(input.projectId);
                const commits = yield* withLibraryQueue(
                  root,
                  Effect.gen(function* () {
                    yield* ensureLibraryRepo(git, root, input.projectId, {
                      isManaged: libraryIsManaged,
                    });
                    const relativePath =
                      input.relativePath === undefined
                        ? undefined
                        : yield* normalizeLibraryRelativePath(input.relativePath);
                    return yield* libraryHistory(git, root, relativePath);
                  }),
                );
                return { root, commits };
              }),
            ),
            "Failed to load library history",
          ),
        [WS_METHODS.projectAgentLibraryRestore]: (input) =>
          requireWsOwnerSession.pipe(
            Effect.andThen(
              rpcEffect(
                withLibraryRootLock(
                  input.projectId,
                  Effect.gen(function* () {
                    const { root, agentConfig, libraryIsManaged } = yield* resolveGroupLibrary(
                      input.projectId,
                    );
                    return yield* withLibraryQueue(
                      root,
                      Effect.gen(function* () {
                        yield* ensureLibraryRepo(git, root, input.projectId, {
                          isManaged: libraryIsManaged,
                        });
                        const relativePath = yield* normalizeLibraryRelativePath(
                          input.relativePath,
                        );
                        const result = yield* restoreLibraryEntry(
                          git,
                          root,
                          relativePath,
                          input.sha,
                        );
                        yield* pushGroupLibraryInBackground(root, agentConfig);
                        return result;
                      }),
                    );
                  }),
                ),
                "Failed to restore the library entry",
              ),
            ),
          ),
        [WS_METHODS.projectAgentLibraryStatus]: (input) =>
          rpcEffect(
            withLibraryRootLock(
              input.projectId,
              Effect.gen(function* () {
                const { root, agentConfig } = yield* resolveGroupLibrary(input.projectId);
                const pushStatus = yield* readLibraryPushStatus(root);
                return {
                  root,
                  remoteConfigured: typeof agentConfig?.libraryRemoteUrl === "string",
                  lastPushAt: pushStatus.lastPushAt,
                  lastPushError: pushStatus.lastPushError,
                };
              }),
            ),
            "Failed to load library status",
          ),
        [WS_METHODS.projectAgentResolveWorker]: (input) =>
          rpcEffect(
            requireClientHub(input).pipe(
              Effect.andThen(projectAgentService.resolveWorkerAlert(input, { kind: "user" })),
            ),
            "Failed to resolve worker alert",
          ),
        [WS_METHODS.subscribeProjectAgentEvents]: (input, { clientId }) =>
          streamAdmission.guard(
            clientId,
            { key: `projectAgent.events:${input.projectId}` },
            Stream.unwrap(
              requireClientHub(input).pipe(Effect.as(projectAgentService.streamEvents(input))),
            ).pipe(Stream.mapError((cause) => toWsRpcError(cause, "Project event stream failed"))),
          ),
        [WS_METHODS.subscribeAutomationEvents]: (_, { clientId }) =>
          streamAdmission.guard(
            clientId,
            { key: "automation.events" },
            scopeAutomationEvents(
              Stream.merge(
                Stream.fromEffect(
                  automationService.list({}).pipe(
                    Effect.map(
                      ({ definitions, runs, memories }): AutomationStreamEvent => ({
                        type: "snapshot",
                        definitions,
                        runs,
                        memories,
                      }),
                    ),
                  ),
                ),
                automationService.streamEvents,
              ),
            ).pipe(
              Stream.mapError((cause) => toWsRpcError(cause, "Automation event stream failed")),
            ),
          ),
        // Keep refusal handling for hosts that do not offer Tasks.
        [WS_METHODS.todoList]: () =>
          whenTasksEnabled(
            // TodoService scopes to-dos to the caller itself.
            rpcEffect(todoService.list(), "Failed to list tasks"),
          ),
        [WS_METHODS.todoCreate]: (input) =>
          whenTasksEnabled(
            rpcEffect(
              requireClientProject(input.projectId).pipe(Effect.andThen(todoService.create(input))),
              "Failed to create task",
            ),
          ),
        [WS_METHODS.todoUpdate]: (input) =>
          whenTasksEnabled(
            rpcEffect(
              requireClientProject(input.projectId).pipe(
                Effect.andThen(requireClientThread(input.threadId)),
                Effect.andThen(todoService.update(input)),
              ),
              "Failed to update task",
            ),
          ),
        [WS_METHODS.todoDelete]: (input) =>
          whenTasksEnabled(rpcEffect(todoService.delete(input), "Failed to delete task")),
        [WS_METHODS.subscribeTodoEvents]: (_, { clientId }) =>
          tasksEnabled
            ? streamAdmission.guard(
                clientId,
                { key: "todo.events" },
                scopeTodoEvents(todoService.streamChanges).pipe(
                  Stream.mapError((cause) => toWsRpcError(cause, "Task event stream failed")),
                ),
              )
            : Stream.fail(tasksUnavailableError()),

        // Multi-device N-way real-time UI sync & ephemeral presence hub.
        [UI_SYNC_WS_METHODS.getSnapshot]: () =>
          rpcEffect(uiSyncService.getSnapshot(), "Failed to read UI sync snapshot"),
        [UI_SYNC_WS_METHODS.seedIfEmpty]: (input) =>
          rpcEffect(uiSyncService.seedIfEmpty(input), "Failed to seed UI sync state"),
        [UI_SYNC_WS_METHODS.applyOps]: (input) =>
          rpcEffect(uiSyncService.applyOps(input), "Failed to apply UI sync updates"),
        [UI_SYNC_WS_METHODS.updatePresence]: (input, { headers }) =>
          rpcEffect(
            Effect.gen(function* () {
              const connectionKey = Headers.get(headers, WS_CONNECTION_SESSION_HEADER);
              if (typeof connectionKey === "string" && connectionKey.length > 0) {
                const key = connectionKey;
                const previousClientId = presenceClientIdByConnectionKey.get(key);
                if (previousClientId !== input.clientId) {
                  presenceClientIdByConnectionKey.set(key, input.clientId);
                  if (!previousClientId) {
                    connectionSessions.onClose(key, () => {
                      const staleClientId = presenceClientIdByConnectionKey.get(key);
                      presenceClientIdByConnectionKey.delete(key);
                      if (staleClientId) {
                        Effect.runFork(uiSyncService.removePresence(staleClientId));
                      }
                    });
                  }
                }
              }
              yield* uiSyncService.updatePresence(input);
            }),
            "Failed to update presence",
          ),
        [UI_SYNC_WS_METHODS.subscribe]: (_, { clientId }) =>
          streamAdmission.guard(
            clientId,
            { key: "uiSync.events" },
            Stream.unwrap(uiSyncService.subscribe).pipe(
              Stream.mapError((cause) => toWsRpcError(cause, "UI sync stream failed")),
            ),
          ),

        ...makeWsDeviceHandlers(deviceService),
        [DEVICE_WS_METHODS.subscribeEvents]: (_, { clientId }) =>
          streamAdmission.guard(
            clientId,
            { key: "device.events" },
            // Device pushes are lossy by design: thread state is a versioned
            // full snapshot, so a client that falls behind converges on the
            // next one rather than needing every intermediate state.
            //
            // `Stream.never`, not `Stream.empty`, where no device engine can
            // run. This is an infinite subscription, and the client treats one
            // that completes as a zombie socket: it forces a full reconnect to
            // recover it, and an empty stream completes instantly, so the pair
            // loops. That churn restarts every other subscription with it,
            // which is how unrelated RPCs began missing their replies on Linux
            // CI. Staying open and silent is what "no events will ever arrive"
            // actually means.
            //
            // Gated on `supported`, not just on the service existing: the layer
            // is provided on every platform so callers need not branch on null,
            // and off darwin it resolves to a service whose backend reports
            // unsupported-platform. `makeWsDeviceHandlers` already branches the
            // same way.
            deviceService?.supported !== true
              ? Stream.never
              : bufferLiveUiStream(
                  Stream.callback<DeviceEvent>((queue) =>
                    Effect.gen(function* () {
                      const unsubscribe = deviceService.manager.onEvent((event) => {
                        Effect.runFork(Queue.offer(queue, event).pipe(Effect.asVoid));
                      });
                      yield* Effect.addFinalizer(() => Effect.sync(unsubscribe));
                    }),
                  ),
                  { label: "device.events" },
                ),
          ),

        ...computerHandlers,
        [COMPUTER_WS_METHODS.getAuditHistory]: (input) =>
          requireWsOwnerSession.pipe(
            Effect.andThen(computerHandlers[COMPUTER_WS_METHODS.getAuditHistory](input)),
          ),
        [COMPUTER_WS_METHODS.getThreadState]: (input, { headers }) =>
          requireClientThread(input.threadId).pipe(
            Effect.andThen(
              Effect.suspend(() => {
                computerInterests.watch(
                  Headers.get(headers, WS_CONNECTION_SESSION_HEADER),
                  input.threadId,
                );
                return computerHandlers[COMPUTER_WS_METHODS.getThreadState](input);
              }),
            ),
          ),
        [COMPUTER_WS_METHODS.subscribeEvents]: (_, { clientId, headers }) =>
          streamAdmission.guard(
            clientId,
            { key: "computer.events" },
            computerService?.supported !== true
              ? Stream.never
              : bufferLiveUiStream(
                  Stream.callback<ComputerEvent>((queue) =>
                    Effect.gen(function* () {
                      const connectionKey = Headers.get(headers, WS_CONNECTION_SESSION_HEADER);
                      const unsubscribe = computerInterests.subscribe(
                        connectionKey,
                        computerService.manager.onEvent.bind(computerService.manager),
                        (event) => {
                          Effect.runFork(Queue.offer(queue, event).pipe(Effect.asVoid));
                        },
                      );
                      // Socket cleanup owns interests; a stream retry only
                      // replaces its listener and must retain every live view.
                      yield* Effect.addFinalizer(() => Effect.sync(unsubscribe));
                    }),
                  ),
                  { label: "computer.events" },
                ),
          ),
      });

      // On a shared server, RPCs that read, write or run git on a folder must name a folder this
      // client owns (see clientPathAccess.ts). An unscoped server keeps the handlers untouched.
      if (!config.clientScoped) return handlers;
      return guardClientPaths(handlers, {
        readModel: orchestrationEngine.getReadModel(),
        worktreesDir: config.worktreesDir,
        scratchWorkspacesRoot: resolveScratchWorkspacesRoot(),
        denied: () => new WsRpcError({ message: "That folder does not belong to this computer." }),
      });
    }),
  );

export const makeWsRpcLayer = () =>
  Layer.merge(makeWsRpcHandlersLayer(), wsRequestAdmissionMiddlewareLayer);

const makeRpcWebSocketHttpEffect = Effect.gen(function* () {
  // Keep handler-owned jobs alive for the HTTP server lifetime. Effect.provide
  // with a Layer would close its build scope as soon as this constructor returns.
  const handlers = yield* Layer.buildWithScope(
    makeWsRpcLayer().pipe(Layer.provideMerge(RpcSerialization.layerJson)),
    yield* Effect.scope,
  );
  return yield* RpcServer.toHttpEffectWebsocket(AdmittedWsFeatureRpcGroup, {
    spanPrefix: "ws.rpc",
    spanAttributes: {
      "rpc.transport": "websocket",
      "rpc.system": "effect-rpc",
    },
    // JSON keeps the wire format symmetric with any web build. A serialization
    // mismatch on this single multiplexed socket is a hard connect failure, and the
    // desktop/dev setup routinely runs server and web on independently-built copies.
  }).pipe(Effect.provide(handlers));
});

const makeBootstrapWebSocketHttpEffect = RpcServer.toHttpEffectWebsocket(WsBootstrapRpcGroup, {
  spanPrefix: "ws.bootstrap",
  spanAttributes: {
    "rpc.transport": "websocket",
    "rpc.system": "effect-rpc",
  },
}).pipe(
  Effect.provide(
    WsBootstrapRpcGroup.toLayer(
      Effect.succeed(
        WsBootstrapRpcGroup.of({
          [WS_BOOTSTRAP_METHOD]: negotiateWsCompatibility,
        }),
      ),
    ).pipe(Layer.provideMerge(RpcSerialization.layerJson)),
  ),
);

function trustedWebSocketRequestUrl(
  request: HttpServerRequest.HttpServerRequest,
  config: ServerConfigShape,
): URL | null {
  const url = HttpServerRequest.toURL(request);
  return url &&
    !shouldRejectUntrustedRequestOrigin({
      rawOrigin: request.headers.origin,
      requestOrigin: url.origin,
      config,
    })
    ? url
    : null;
}

export function authenticateRpcWebSocketUpgrade(input: {
  readonly config: Pick<ServerConfigShape, "authToken" | "host" | "publicUrl">;
  readonly legacyToken: string | null;
  readonly request: AuthRequest;
  readonly serverAuth: Pick<ServerAuthShape, "authenticateWebSocketUpgrade">;
}): Effect.Effect<AuthenticatedSession | null, AuthError> {
  if (
    !requiresWebSocketAuthentication(input.config) ||
    (isLoopbackHost(input.config.host) &&
      !input.config.publicUrl &&
      input.legacyToken === input.config.authToken)
  ) {
    return Effect.succeed(null);
  }
  return input.serverAuth.authenticateWebSocketUpgrade(input.request);
}

/**
 * Apply the feature socket's authentication policy to the separate device
 * frame socket. The desktop bridge still supplies the loopback-only legacy
 * `?token=` credential, so this path must share the same compatibility rule as
 * the RPC socket rather than calling ServerAuth directly.
 */
export function authorizeDeviceFrameWebSocketUpgrade(input: {
  readonly config: Pick<ServerConfigShape, "authToken" | "host" | "publicUrl">;
  readonly legacyToken: string | null;
  readonly request: AuthRequest;
  readonly serverAuth: Pick<ServerAuthShape, "authenticateWebSocketUpgrade">;
}): Effect.Effect<boolean> {
  return authenticateRpcWebSocketUpgrade(input).pipe(
    Effect.as(true),
    Effect.orElseSucceed(() => false),
  );
}

/** Computer still frames use the same trusted-origin and authentication policy. */
export const authorizeComputerFrameWebSocketUpgrade = authorizeDeviceFrameWebSocketUpgrade;

export function makeWebsocketRpcRouteLayer<R>(
  rpcWebSocketHttpEffectSource: Effect.Effect<
    Effect.Effect<
      HttpServerResponse.HttpServerResponse,
      never,
      HttpServerRequest.HttpServerRequest | Scope.Scope
    >,
    never,
    R
  >,
) {
  return Layer.effectDiscard(
    Effect.gen(function* () {
      const rpcWebSocketHttpEffect = yield* rpcWebSocketHttpEffectSource;
      const connectionSessions = yield* WsConnectionSessions;
      const router = yield* HttpRouter.HttpRouter;
      // RPC handlers run on fibers forked from the layer-build scope, not from
      // this per-connection fiber, so the authenticated session cannot be
      // provided as a plain service around rpcWebSocketHttpEffect. Instead the
      // session is registered for the connection's lifetime and its key is
      // injected as a synthetic upgrade header; the admission middleware
      // resolves it back into handler-scoped services on every request.
      const runWithConnectionSession = (
        request: HttpServerRequest.HttpServerRequest,
        session: WsConnectionSession,
      ) =>
        Effect.gen(function* () {
          const sessionKey = yield* connectionSessions.register(session);
          return yield* rpcWebSocketHttpEffect.pipe(
            Effect.provideService(
              HttpServerRequest.HttpServerRequest,
              request.modify({
                headers: Headers.set(request.headers, WS_CONNECTION_SESSION_HEADER, sessionKey),
              }),
            ),
          );
        });
      yield* router.add(
        "GET",
        WS_FEATURE_PATH,
        Effect.gen(function* () {
          const request = yield* HttpServerRequest.HttpServerRequest;
          const config = yield* ServerConfig;
          const serverAuth = yield* ServerAuth;
          const sessions = yield* SessionCredentialService;
          const url = trustedWebSocketRequestUrl(request, config);
          if (!url) {
            return HttpServerResponse.text("Forbidden", { status: 403 });
          }
          const compatibilityError = validateWsFeatureCompatibility(url.searchParams);
          if (compatibilityError) {
            return HttpServerResponse.jsonUnsafe(compatibilityError, {
              status: 426,
              headers: { "Cache-Control": "no-store" },
            });
          }
          const clientScope = clientScopeFromUpgrade(url.searchParams, config.clientScoped);
          if (clientScope === "invalid") {
            return HttpServerResponse.text("This server needs a client id.", { status: 400 });
          }
          const legacyToken = url.searchParams.get("token");
          const authenticatedSession = yield* authenticateRpcWebSocketUpgrade({
            config,
            legacyToken,
            request: makeEffectAuthRequest(request),
            serverAuth,
          });

          if (!authenticatedSession) {
            return yield* runWithConnectionSession(request, {
              role: "owner",
              attachmentPrincipal: LOCAL_LOOPBACK_ATTACHMENT_PRINCIPAL,
              clientScope,
            });
          }

          return yield* sessions.runAuthenticatedConnection(
            authenticatedSession.sessionId,
            runWithConnectionSession(request, {
              role: authenticatedSession.role,
              attachmentPrincipal: attachmentPrincipalForSession(authenticatedSession.sessionId),
              clientScope,
            }),
          );
        }).pipe(
          Effect.catchTags({
            AuthError: (error) => Effect.succeed(authErrorResponse(error)),
            SessionCapacityError: (error) =>
              Effect.succeed(
                HttpServerResponse.text(error.message, {
                  status: 429,
                  headers: {
                    "Cache-Control": "no-store",
                    "Retry-After": String(error.retryAfterSeconds),
                  },
                }),
              ),
            SessionCredentialError: (error) =>
              Effect.succeed(HttpServerResponse.text(error.message, { status: 401 })),
          }),
        ),
      );
    }),
  );
}

// Negotiation over plain HTTP: a connect costs exactly one WebSocket upgrade
// instead of the legacy bootstrap-socket round trip. Advertised to clients via
// the "transport.http-negotiate" capability; the WS_BOOTSTRAP_PATH socket stays
// available for older clients during rollout.
function makeWsNegotiateHttpRouteLayer() {
  return Layer.effectDiscard(
    Effect.gen(function* () {
      const router = yield* HttpRouter.HttpRouter;
      yield* router.add(
        "GET",
        WS_NEGOTIATE_HTTP_PATH,
        Effect.gen(function* () {
          const request = yield* HttpServerRequest.HttpServerRequest;
          const config = yield* ServerConfig;
          const url = trustedWebSocketRequestUrl(request, config);
          if (!url) {
            // Same no-store discipline as the negotiated responses: an
            // intermediary must never cache a refusal keyed on our behalf.
            return HttpServerResponse.text("Forbidden", {
              status: 403,
              headers: { "Cache-Control": "no-store", Vary: "Origin" },
            });
          }
          // The desktop app fetches cross-origin (saint://app); reflect only
          // origins the WS upgrade itself would trust.
          const origin = normalizeCorsOrigin(request.headers.origin);
          const corsHeaders =
            origin && isTrustedAppOrigin({ origin, requestOrigin: url.origin, config })
              ? { "Access-Control-Allow-Origin": origin, Vary: "Origin" }
              : {};
          const headers = { "Cache-Control": "no-store", ...corsHeaders };
          const input = parseWsNegotiateSearchParams(url.searchParams);
          if (input instanceof WsCompatibilityError) {
            return HttpServerResponse.jsonUnsafe(input, { status: 426, headers });
          }
          return yield* negotiateWsCompatibility(input).pipe(
            Effect.map((result) => HttpServerResponse.jsonUnsafe(result, { status: 200, headers })),
            Effect.catch((error) =>
              Effect.succeed(HttpServerResponse.jsonUnsafe(error, { status: 426, headers })),
            ),
          );
        }),
      );
    }),
  );
}

function makeWebsocketBootstrapRouteLayer<R>(
  bootstrapWebSocketHttpEffectSource: Effect.Effect<
    Effect.Effect<
      HttpServerResponse.HttpServerResponse,
      never,
      HttpServerRequest.HttpServerRequest | Scope.Scope
    >,
    never,
    R
  >,
) {
  return Layer.effectDiscard(
    Effect.gen(function* () {
      const bootstrapWebSocketHttpEffect = yield* bootstrapWebSocketHttpEffectSource;
      const router = yield* HttpRouter.HttpRouter;
      yield* router.add(
        "GET",
        WS_BOOTSTRAP_PATH,
        Effect.gen(function* () {
          const request = yield* HttpServerRequest.HttpServerRequest;
          const config = yield* ServerConfig;
          const url = trustedWebSocketRequestUrl(request, config);
          if (!url) {
            return HttpServerResponse.text("Forbidden", { status: 403 });
          }
          return yield* bootstrapWebSocketHttpEffect;
        }),
      );
    }),
  );
}

// Both negotiation surfaces: the single-handshake HTTP endpoint and the legacy
// bootstrap socket kept for older clients during rollout. Exported separately
// so route-level tests can mount them beside a custom feature RPC group.
export const makeWebsocketNegotiationRouteLayer = () =>
  Layer.merge(
    makeWsNegotiateHttpRouteLayer(),
    makeWebsocketBootstrapRouteLayer(makeBootstrapWebSocketHttpEffect),
  );

/**
 * Video rides a second WebSocket (see `deviceFrameRoute`), so it is admitted by
 * the same rules as the RPC upgrade: trusted origin, then whatever
 * authentication the config requires.
 */
const deviceFrameRouteLayer = makeDeviceFrameRouteLayer({
  authorizeUpgrade: (request) =>
    Effect.gen(function* () {
      const config = yield* ServerConfig;
      const serverAuth = yield* ServerAuth;
      const url = trustedWebSocketRequestUrl(request, config);
      if (url === null) return false;
      return yield* authorizeDeviceFrameWebSocketUpgrade({
        config,
        legacyToken: url.searchParams.get("token"),
        request: makeEffectAuthRequest(request),
        serverAuth,
      });
    }),
});

const computerFrameRouteLayer = makeComputerFrameRouteLayer({
  authorizeUpgrade: (request) =>
    Effect.gen(function* () {
      const config = yield* ServerConfig;
      const serverAuth = yield* ServerAuth;
      const url = trustedWebSocketRequestUrl(request, config);
      if (url === null) return false;
      return yield* authorizeComputerFrameWebSocketUpgrade({
        config,
        legacyToken: url.searchParams.get("token"),
        request: makeEffectAuthRequest(request),
        serverAuth,
      });
    }),
});

/**
 * Builds the WebSocket routes around one connection-session registry. The
 * registry must be provided here so the upgrade route and the RPC middleware
 * (built from the same source effect) share one instance; the server passes
 * its own instance so idle-exit can observe live connections.
 */
export const makeWebsocketRpcRoutesLayer = (
  connectionSessionsLayer: Layer.Layer<WsConnectionSessions> = WsConnectionSessionsLive,
) =>
  Layer.mergeAll(
    deviceFrameRouteLayer,
    computerFrameRouteLayer,
    makeWebsocketNegotiationRouteLayer(),
    makeWebsocketRpcRouteLayer(makeRpcWebSocketHttpEffect).pipe(
      Layer.provide(connectionSessionsLayer),
    ),
  );

export const websocketRpcRouteLayer = makeWebsocketRpcRoutesLayer();
