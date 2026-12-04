import { describe, expect, it } from "vitest";

import { decodeAppSlashCommandResult, parseAppHandledSlashCommand } from "./appSlashCommandResult";

describe("parseAppHandledSlashCommand", () => {
  it("matches the commands Saint answers, with arguments", () => {
    expect(parseAppHandledSlashCommand("/usage")).toEqual({ command: "usage", args: "" });
    expect(parseAppHandledSlashCommand(" /MCP list ")).toEqual({ command: "mcp", args: "list" });
    expect(parseAppHandledSlashCommand("/usages")).toBeNull();
    expect(parseAppHandledSlashCommand("why /usage")).toBeNull();
    expect(parseAppHandledSlashCommand("/goal ship")).toBeNull();
  });
});

describe("decodeAppSlashCommandResult", () => {
  it("decodes a stored result and drops malformed parts", () => {
    expect(
      decodeAppSlashCommandResult({
        command: "mcp",
        args: "",
        provider: "antigravity",
        capturedAt: "2026-12-04T05:00:00.000Z",
        mcp: { live: true, servers: [{ name: "saint", status: "configured" }, { name: 3 }] },
      }),
    ).toEqual({
      command: "mcp",
      args: "",
      provider: "antigravity",
      capturedAt: "2026-12-04T05:00:00.000Z",
      mcp: { live: true, servers: [{ name: "saint", status: "configured" }] },
    });
  });

  it("rejects payloads that are not a result", () => {
    expect(decodeAppSlashCommandResult(null)).toBeNull();
    expect(
      decodeAppSlashCommandResult({ command: "rm", provider: "x", capturedAt: "t" }),
    ).toBeNull();
  });
});
