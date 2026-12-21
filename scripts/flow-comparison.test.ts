import { assert, describe, it } from "@effect/vitest";

import { comparableFlowExit } from "./lib/flow-comparison.ts";

const flowId = "flow-00000000-0000-4000-8000-000000000001";
const node = {
  flowId,
  nodeId: "plan",
  attempts: 1,
  threadId: "flow-3bedb509b84154c1aed28fa5a93adf15",
};
const view = { run: { id: flowId }, nodes: [node] };
const compared = { ...view, nodes: [{ ...node, threadId: "<verified-flow-thread>" }] };

describe("flow conformance", () => {
  it("checks the derived ID before comparing start and nested views", () => {
    const reply = { _tag: "Success", value: view };
    assert.deepEqual(comparableFlowExit("flow.start", reply), { ...reply, value: compared });
    for (const method of ["flow.get", "flow.action"]) {
      const nested = { _tag: "Success", value: { view, other: 1 } };
      assert.deepEqual(comparableFlowExit(method, nested), {
        ...nested,
        value: { view: compared, other: 1 },
      });
    }
    assert.equal(reply.value.nodes[0]?.threadId, "flow-3bedb509b84154c1aed28fa5a93adf15");
    assert.strictEqual(comparableFlowExit("other", reply), reply);
  });
  it("keeps mismatched IDs, attempts, nodes and run references visible", () => {
    for (const patch of [
      { attempts: 2 },
      { nodeId: "other" },
      { flowId: "flow-other" },
      { threadId: "flow-00000000000000000000000000000000" },
      { threadId: null },
    ]) {
      const reply = { _tag: "Success", value: { ...view, nodes: [{ ...node, ...patch }] } };
      assert.deepEqual(comparableFlowExit("flow.start", reply), reply);
    }
  });
});
