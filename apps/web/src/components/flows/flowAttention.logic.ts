// FILE: flowAttention.logic.ts
// Purpose: What in the running flows waits for a person — held steps, held hand-offs and
//          agents that wait for a tool approval in their chat — ranked riskiest first so a batch approval starts with what matters most.
// Layer: Web flow view logic
// Exports: collectFlowAttention, flowStepAwaitsApproval, heldHandOffs, FlowAttentionItem

import type {
  FlowActionInput,
  FlowNodeRun,
  FlowRunView,
  FlowSpec,
  ThreadId,
} from "@saint/contracts";

import { edgeKey } from "./flowCanvas.logic";

export interface FlowAttentionItem {
  readonly key: string;
  readonly flowId: FlowRunView["run"]["id"];
  readonly projectId: FlowRunView["run"]["projectId"];
  readonly flowName: string;
  readonly title: string;
  readonly detail: string | null;
  /** 0 is the riskiest. */
  readonly risk: number;
  /** The flow.action that approves it, or the chat where only the person can. */
  readonly next:
    | { readonly approve: Omit<FlowActionInput, "flowId"> }
    | { readonly openChat: ThreadId };
}

/** What the thread list knows of a step's chat. */
export type FlowThreadSummaries = Readonly<
  Record<string, { readonly hasPendingApprovals: boolean } | undefined>
>;

/** Whether the step's agent stands still until a tool is approved in its chat. */
export function flowStepAwaitsApproval(
  node: Pick<FlowNodeRun, "status" | "threadId"> | undefined,
  threads: FlowThreadSummaries,
): boolean {
  if (node?.status !== "running" || !node.threadId) return false;
  return threads[node.threadId]?.hasPendingApprovals === true;
}

/** Hand-offs of an active flow that only an approval lets through, into one step or all. */
export function heldHandOffs(
  { run, nodes, approvedEdges }: FlowRunView,
  into?: string,
): FlowSpec["edges"] {
  if (run.status !== "running" && run.status !== "paused") return [];
  const status = new Map(nodes.map((node) => [node.nodeId, node.status]));
  return run.spec.edges.filter((edge) => {
    const to = status.get(edge.to);
    return (
      edge.policy === "hold" &&
      (into === undefined || edge.to === into) &&
      !approvedEdges.includes(edgeKey(edge)) &&
      status.get(edge.from) === "settled" &&
      // The server blocks a step that has nothing else left to wait for.
      (to === "pending" || to === "blocked")
    );
  });
}

/**
 * Protected-file edits, then failed gates, then other held steps and tool approvals, then held
 * hand-offs.
 */
export function collectFlowAttention(
  views: ReadonlyArray<FlowRunView>,
  /** The chats of the steps for which `flowStepAwaitsApproval` holds. */
  awaitingApproval: ReadonlySet<string> = new Set(),
): FlowAttentionItem[] {
  const items: FlowAttentionItem[] = [];
  for (const view of views) {
    const { run, nodes } = view;
    if (run.status !== "running" && run.status !== "paused") continue;
    const base = { flowId: run.id, projectId: run.projectId, flowName: run.spec.name };
    for (const node of nodes) {
      if (node.threadId && awaitingApproval.has(node.threadId)) {
        items.push({
          ...base,
          key: `${run.id}:${node.nodeId}`,
          title: `${node.nodeId} needs approval`,
          detail: "Its agent waits in the chat.",
          risk: 2,
          next: { openChat: node.threadId },
        });
      }
      if (node.status !== "needs_you") continue;
      const gate = node.lastGate ?? null;
      const risk = gate?.protectedEdits.length ? 0 : gate && !gate.passed ? 1 : 2;
      items.push({
        ...base,
        key: `${run.id}:${node.nodeId}`,
        title: `${node.nodeId} needs you`,
        detail: gate?.protectedEdits.length
          ? `Edited protected files: ${gate.protectedEdits.join(", ")}`
          : node.statusReason,
        risk,
        next: { approve: { action: "approveNode", nodeId: node.nodeId } },
      });
    }
    for (const edge of heldHandOffs(view)) {
      items.push({
        ...base,
        key: `${run.id}:${edgeKey(edge)}`,
        title: `Hand-off ${edge.from} → ${edge.to}`,
        detail: "Waits for your approval.",
        risk: 3,
        next: { approve: { action: "approveEdge", from: edge.from, to: edge.to } },
      });
    }
  }
  return items.toSorted((a, b) => a.risk - b.risk || a.key.localeCompare(b.key));
}
