import { ORCHESTRATION_WS_METHODS, WS_METHODS } from "@saint/contracts";
import { describe, expect, it } from "vitest";

import {
  classifyWsRequest,
  makeWsRequestCapacityError,
  WS_REQUEST_CLASS_LIMITS,
} from "./wsRequestClass";

describe("wsRequestClass", () => {
  it("never lets work that waits for a model take the place of a Git or chat read", () => {
    for (const method of [
      WS_METHODS.serverGenerateThreadRecap,
      WS_METHODS.gitSummarizeDiff,
      WS_METHODS.providerCompactThread,
      WS_METHODS.serverListProviderUsage,
    ]) {
      expect(classifyWsRequest(method)).toBe("long-running");
    }
    expect(classifyWsRequest(WS_METHODS.gitReadWorkingTreeDiff)).toBe("expensive-read");
    expect(classifyWsRequest(ORCHESTRATION_WS_METHODS.getThreadDetailSnapshot)).toBe(
      "expensive-read",
    );
  });

  it("keeps the per-connection budgets", () => {
    expect(WS_REQUEST_CLASS_LIMITS).toEqual({
      control: 16,
      standard: 12,
      "expensive-read": 8,
      "long-running": 6,
    });
    expect(classifyWsRequest(ORCHESTRATION_WS_METHODS.dispatchCommand)).toBe("control");
    expect(classifyWsRequest(ORCHESTRATION_WS_METHODS.replayEvents)).toBe("expensive-read");
    expect(classifyWsRequest(WS_METHODS.gitListBranches)).toBe("standard");
  });

  it("builds the retryable capacity rejection clients depend on", () => {
    expect(makeWsRequestCapacityError("expensive-read")).toMatchObject({
      code: "RPC_EXPENSIVE_READ_CAPACITY_EXCEEDED",
      retryable: true,
      retryAfterMs: 250,
    });
    for (const requestClass of ["standard", "control"] as const) {
      expect(makeWsRequestCapacityError(requestClass)).toMatchObject({
        code: "RPC_REQUEST_CAPACITY_EXCEEDED",
        retryable: true,
        retryAfterMs: 250,
        message: `WebSocket ${requestClass} request capacity exceeded.`,
      });
    }
  });
});
