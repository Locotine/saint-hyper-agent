import type { ProviderKind } from "@saint/contracts";
import { INLINE_VISUALS_BETA_FEATURE } from "@saint/shared/betaFeatures";

import { isServerBetaFeatureEnabled } from "../betaFeatureGate.ts";

import { computerToolInstructions } from "./computerGuidance.ts";

/** Canonical, versioned host policy delivered to every supported provider. */
export const SAINT_HARNESS_POLICY_VERSION = "2026-12-12.1";
export const SAINT_HARNESS_POLICY_MARKER = `[Saint harness policy ${SAINT_HARNESS_POLICY_VERSION}]`;

export interface SaintHarnessCapabilities {
  readonly gatewayControlAvailable: boolean;
  /**
   * Retained for call-site compatibility. Automation authoring guidance lives
   * only in the create/update automation tool descriptions for every provider.
   */
  readonly automationAuthoring?: "tool-descriptions";
  readonly enableComputerControl?: boolean | undefined;
  /** The session has `workspace:write` (full-access), so Saint patch tools are advertised. */
  readonly workspaceWrite?: boolean | undefined;
  /** The `saint_show_visual` tool is offered by this session. */
  readonly inlineVisuals?: boolean | undefined;
  /**
   * The `device_*` iOS simulator tools can be offered by this server. Defaults
   * to the server platform: the device helper only exists on macOS.
   */
  readonly deviceControl?: boolean | undefined;
  /**
   * "grouped" (default): rarely used gateway tool groups are reached through
   * saint_tools/saint_tool_call. "all": every permitted tool is listed
   * directly (Claude, whose harness already defers MCP schemas).
   */
  readonly toolDisclosure?: "grouped" | "all" | undefined;
}

const DEVICE_TOOLS_PLATFORM = process.platform === "darwin";

/**
 * Shared by every session, with or without gateway control: answer directly,
 * gather facts with tools instead of speculation, and stop once verified.
 */
const FOCUS_CONTRACT =
  "Work directly: do not restate the request or re-summarize files you just read; when facts are missing, call a tool instead of speculating; batch independent reads and searches in one turn; once checks pass, stop and report.";

/** Whether this server offers inline visuals; the gateway catalog uses the same gate. */
export const SAINT_INLINE_VISUALS_ENABLED = isServerBetaFeatureEnabled(INLINE_VISUALS_BETA_FEATURE);
const INLINE_VISUALS_ENABLED = SAINT_INLINE_VISUALS_ENABLED;

/**
 * Render one truthful policy. Providers without a safely thread-scoped MCP
 * connection still receive host identity, but are never told they can mutate
 * Saint resources.
 */
export function renderSaintHarnessPolicy(capabilities: SaintHarnessCapabilities): string {
  // One line per rule. Tool-specific detail (automation modes, schedules, stop
  // conditions, authoring, browser/device steps) lives in the tool
  // descriptions the model already receives, so it is not repeated here.
  const controlPolicy = capabilities.gatewayControlAvailable
    ? [
        "Use the saint_* tools for Saint threads, projects, automations, and coordination. Detailed rules live in each tool description.",
        ...(capabilities.workspaceWrite === true
          ? [
              "Start unfamiliar workspaces with saint_repo_map, then prefer saint_code_read (outline/symbol/lines), saint_code_search, saint_write_file (for new files), saint_patch_lines/saint_patch_json/saint_patch_symbol/saint_replace_in_files, saint_batch, and saint_run_check over native reads, oldText rewrites, shell file writes, or raw test logs.",
            ]
          : []),
        ...(capabilities.toolDisclosure === "all"
          ? []
          : [
              "Hidden tool groups: inspect exact schemas via saint_tools {group}, then invoke via saint_tool_call {name, arguments}.",
            ]),
        "For multi-step queries, joins, or api.connectors.*, call saint_api_execute directly via its inline API index (use saint_api_search only if unlisted).",
        "Give a completion report: outcome, checks, limitations. Inspect browser_screenshot({kind:'proof'}); embed artifactPath as ![Result description](/absolute/path.png), also for generated images. No secrets or invented proof; skip open-only proof.",
        "Call saint_e2e_review only when explicitly asked for E2E/end-to-end tests. Do not load it for unrelated work.",
        "For any-language requests involving Saint's in-app browser, use browser_* autonomously as its canonical, complete control surface; never substitute Chrome, Computer Use, Playwright, or OS automation, or change the user's active chat.",
        ...((capabilities.deviceControl ?? DEVICE_TOOLS_PLATFORM)
          ? [
              "For any-language iOS app or simulator request, call device_* directly and autonomously as the canonical, complete control surface; never use xcrun simctl, AppleScript, Appium, idb, or open Simulator.app, because the user watches the streamed pane.",
            ]
          : []),
        "Diagnose threads with saint_list_threads, saint_read_thread, saint_read_thread_activity, saint_read_thread_events, saint_read_thread_runtime_events, and saint_diagnose_thread before SQLite or process logs.",
        "After creating a pull request for the current thread's own deliverable, call saint_set_thread_pull_request; never for one the thread only reviews, references, or discusses.",
        "Provider-native subagent or Task tools do not create Saint threads and must not substitute for an explicit request to create Saint threads.",
        "Hub roles come from the server: the coordinator routes assigned hub work and owns hub automations; workers do their assigned work and cannot create threads or message other threads. Other conversations retain ordinary thread tools.",
        "For a plural thread request, submit one exact saint_create_threads plan whose array length is the requested count. If it fails before returning an operationId, correct the plan and reuse its requestId; after an operationId, retry the same requestId and exact plan. No replacement threads without a new user request.",
        "Select provider, model, and options only from saint_capabilities.targetConstruction; never guess a slug or silently substitute. Codex options.reasoningEffort and Claude Agent options.effort are not interchangeable.",
        "For results, repeat saint_wait_for_threads with runIds until allTerminal, then synthesize. Await native subagents.",
        ...(capabilities.inlineVisuals === true
          ? [
              "When a chart, table, or comparison says more than prose, call saint_show_visual and place its block in your reply.",
            ]
          : []),
        "Prefer saint_create_automation with suggested: true unless the user explicitly asked to create one.",
        'An automation-dispatched turn carries a run envelope in the current user message only, never in a later manual follow-up such as "continue". Such a turn saves durable context with saint_update_automation_memory and must finish with saint_report_automation_result ("silent" only for a successful run needing no attention). Never call this tool for a manual follow-up turn.',
      ]
    : [
        "Saint MCP control is unavailable in this provider session. Do not claim that Saint threads, projects, or automations were created or changed.",
        "Provider-native subagent or Task tools do not create Saint threads. If the user explicitly requests Saint resource management, explain that this session cannot perform it.",
      ];

  return [
    SAINT_HARNESS_POLICY_MARKER,
    "You are running inside Saint. Saint is the host and harness for this session.",
    "For known local files in user-facing Markdown, use readable labels and absolute file URLs, such as [config.ts](file:///absolute/path/config.ts). Relative links are only for the session working directory; otherwise use plain text and never invent a path.",
    'Saint collapses progress and tools under "Worked for...". Final responses must restate every needed scope, plan, decision, result, caveat, instruction, or question. Never request approval using "this", "the above", or another referent available only in collapsed content.',
    "When a structured user-input tool is available for a genuine decision, prefer it and include all decision context in its question or card.",
    "Think in the user's language.",
    FOCUS_CONTRACT,
    ...controlPolicy,
    ...(capabilities.gatewayControlAvailable && capabilities.enableComputerControl === true
      ? [computerToolInstructions()]
      : []),
  ].join("\n");
}

export const SAINT_GATEWAY_HARNESS_POLICY = renderSaintHarnessPolicy({
  gatewayControlAvailable: true,
  inlineVisuals: INLINE_VISUALS_ENABLED,
});

export interface SaintHarnessPolicyDeliveryState {
  harnessPolicyDelivered?: boolean | undefined;
  enableComputerControl?: boolean | undefined;
  workspaceWrite?: boolean | undefined;
}

const PROVIDERS_WITH_THREAD_SCOPED_SAINT_MCP = new Set<ProviderKind>([
  "codex",
  "claudeAgent",
  "antigravity",
  "cursor",
  "grok",
  "droid",
  "devin",
  "opencode",
  "pi",
  "omp",
]);

export function providerHasSaintGatewayControl(input: {
  readonly provider: ProviderKind;
  readonly scopedGatewayConnectionAvailable: boolean;
}): boolean {
  return (
    input.scopedGatewayConnectionAvailable &&
    PROVIDERS_WITH_THREAD_SCOPED_SAINT_MCP.has(input.provider)
  );
}

/** Return the private host-context block exactly once for one provider session. */
export function takeSaintHarnessPolicyForSession(
  state: SaintHarnessPolicyDeliveryState,
  capabilities: SaintHarnessCapabilities,
): string | null {
  if (state.harnessPolicyDelivered === true) return null;
  state.harnessPolicyDelivered = true;
  return [
    "<saint_host_context>",
    renderSaintHarnessPolicy(capabilities),
    "</saint_host_context>",
  ].join("\n");
}

/**
 * Provider-aware delivery guard. The transport flag must only become true
 * after a provider has installed thread-scoped gateway tools successfully.
 */
export function takeSaintHarnessPolicyForProviderSession(
  state: SaintHarnessPolicyDeliveryState,
  input: {
    readonly provider: ProviderKind;
    readonly scopedGatewayConnectionAvailable: boolean;
  },
): string | null {
  return takeSaintHarnessPolicyForSession(state, {
    gatewayControlAvailable: providerHasSaintGatewayControl(input),
    enableComputerControl: state.enableComputerControl === true,
    workspaceWrite: state.workspaceWrite === true,
    inlineVisuals: INLINE_VISUALS_ENABLED,
  });
}

export function takeSaintHarnessPolicyTextPartForProviderSession(
  state: SaintHarnessPolicyDeliveryState,
  input: {
    readonly provider: ProviderKind;
    readonly scopedGatewayConnectionAvailable: boolean;
  },
): { readonly type: "text"; readonly text: string } | null {
  const text = takeSaintHarnessPolicyForProviderSession(state, input);
  return text === null ? null : { type: "text", text };
}
