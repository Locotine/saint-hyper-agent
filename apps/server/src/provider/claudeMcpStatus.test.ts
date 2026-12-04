import type { McpServerStatus } from "@anthropic-ai/claude-agent-sdk";
import { describe, expect, it } from "vitest";

import { formatClaudeMcpStatusResult } from "./claudeMcpStatus.ts";

describe("formatClaudeMcpStatusResult", () => {
  it("reports a state newer than the mapping as configured", () => {
    const statuses = [
      { name: " future ", status: "reconnecting", config: { type: "claudeai-proxy" } },
    ] as unknown as Array<McpServerStatus>;
    expect(formatClaudeMcpStatusResult(statuses)).toEqual({
      supported: true,
      live: true,
      servers: [{ name: "future", status: "configured", transport: "claudeai-proxy" }],
    });
  });

  it("keeps a zero tool count and omits blank optional fields", () => {
    expect(
      formatClaudeMcpStatusResult([
        { name: "empty", status: "disabled", tools: [], scope: " ", error: "" },
      ]),
    ).toEqual({
      supported: true,
      live: true,
      servers: [{ name: "empty", status: "disabled", toolCount: 0 }],
    });
  });
});
