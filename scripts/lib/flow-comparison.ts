import { createHash } from "node:crypto";

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

// Each server allocates its own run UUID. Only replace the derived thread ID
// after verifying its run, node and attempt against the original response.
export function comparableFlowExit(method: string, exit: unknown): unknown {
  if (method !== "flow.start" && method !== "flow.action" && method !== "flow.get") return exit;
  if (!isRecord(exit)) return exit;
  const { _tag: tag, value } = exit;
  if (tag !== "Success" || !isRecord(value)) return exit;
  const view = method === "flow.start" ? value : value.view;
  if (!isRecord(view) || !isRecord(view.run) || !Array.isArray(view.nodes)) return exit;
  const flowId = view.run.id;
  if (
    typeof flowId !== "string" ||
    !/^flow-[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}$/i.test(flowId)
  )
    return exit;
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
    const digest = createHash("sha256")
      .update(JSON.stringify({ attempt, flowId, nodeId }))
      .digest("hex")
      .slice(0, 32);
    return threadId === `flow-${digest}` ? { ...node, threadId: "<verified-flow-thread>" } : node;
  });
  const compared = { ...view, nodes };
  return { ...exit, value: method === "flow.start" ? compared : { ...value, view: compared } };
}
