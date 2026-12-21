import { createHash } from "node:crypto";

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

const FLOW_ID = /^flow-[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}$/i;
// Attempts a run may have used. Usage keys are checked against each one.
const MAX_VERIFIED_ATTEMPT = 20;

function flowThreadId(flowId: string, nodeId: string, attempt: number): string {
  const digest = createHash("sha256")
    .update(JSON.stringify({ attempt, flowId, nodeId }))
    .digest("hex")
    .slice(0, 32);
  return `flow-${digest}`;
}

// Usage is keyed by thread ID and counts tokens a live provider reported. Keys
// are replaced only when they derive from this run and one of its spec nodes;
// counts keep only whether any spend was recorded.
function comparableRunUsage(run: Record<string, unknown>): Record<string, unknown> {
  const { id: flowId, spec, usage } = run;
  if (typeof flowId !== "string" || !FLOW_ID.test(flowId) || !isRecord(usage)) return run;
  const tokens = usage.tokensByThread;
  if (!isRecord(tokens) || !isRecord(spec) || !Array.isArray(spec.nodes)) return run;
  const owners = new Map<string, string>();
  for (const node of spec.nodes) {
    if (!isRecord(node) || typeof node.id !== "string") continue;
    for (let attempt = 1; attempt <= MAX_VERIFIED_ATTEMPT; attempt += 1) {
      owners.set(flowThreadId(flowId, node.id, attempt), `${node.id}#${attempt}`);
    }
  }
  const comparable: Record<string, unknown> = {};
  for (const [threadId, count] of Object.entries(tokens)) {
    const owner = owners.get(threadId);
    const key = owner === undefined ? threadId : `<verified-flow-thread:${owner}>`;
    comparable[key] =
      owner !== undefined && typeof count === "number" && Number.isSafeInteger(count) && count > 0
        ? "<positive-token-count>"
        : count;
  }
  return { ...run, usage: { ...usage, tokensByThread: comparable } };
}

// Each server allocates its own run UUID. Only replace the derived thread ID
// after verifying its run, node and attempt against the original response.
export function comparableFlowExit(method: string, exit: unknown): unknown {
  if (
    method !== "flow.start" &&
    method !== "flow.action" &&
    method !== "flow.get" &&
    method !== "flow.list"
  )
    return exit;
  if (!isRecord(exit)) return exit;
  const { _tag: tag, value } = exit;
  if (tag !== "Success" || !isRecord(value)) return exit;
  if (method === "flow.list") {
    if (!Array.isArray(value.runs)) return exit;
    const runs = value.runs.map((run: unknown) => (isRecord(run) ? comparableRunUsage(run) : run));
    return { ...exit, value: { ...value, runs } };
  }
  const view = method === "flow.start" ? value : value.view;
  if (!isRecord(view) || !isRecord(view.run) || !Array.isArray(view.nodes)) return exit;
  const flowId = view.run.id;
  if (typeof flowId !== "string" || !FLOW_ID.test(flowId)) return exit;
  const nodes = view.nodes.map((node: unknown) => {
    if (!isRecord(node) || node.flowId !== flowId) return node;
    const { nodeId, attempts: attempt, threadId } = node;
    if (
      typeof nodeId !== "string" ||
      typeof attempt !== "number" ||
      !Number.isSafeInteger(attempt) ||
      attempt < 1 ||
      typeof threadId !== "string"
    )
      return node;
    return threadId === flowThreadId(flowId, nodeId, attempt)
      ? { ...node, threadId: "<verified-flow-thread>" }
      : node;
  });
  const compared = { ...view, run: comparableRunUsage(view.run), nodes };
  return { ...exit, value: method === "flow.start" ? compared : { ...value, view: compared } };
}
