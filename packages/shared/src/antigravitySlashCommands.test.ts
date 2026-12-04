import { describe, expect, it } from "vitest";

import {
  ANTIGRAVITY_SAINT_HANDLED_SLASH_COMMANDS,
  matchAntigravitySaintHandledSlashCommand,
} from "./antigravitySlashCommands";

describe("matchAntigravitySaintHandledSlashCommand", () => {
  it("matches every handled command alone", () => {
    for (const command of ANTIGRAVITY_SAINT_HANDLED_SLASH_COMMANDS) {
      expect(matchAntigravitySaintHandledSlashCommand(`/${command}`)).toBe(command);
    }
  });

  it("matches case-insensitively, with surrounding whitespace and arguments", () => {
    expect(matchAntigravitySaintHandledSlashCommand("  /USAGE  ")).toBe("usage");
    expect(matchAntigravitySaintHandledSlashCommand("/Mcp")).toBe("mcp");
    expect(matchAntigravitySaintHandledSlashCommand("/usage is slow, why?")).toBe("usage");
    expect(matchAntigravitySaintHandledSlashCommand("/model\tgemini")).toBe("model");
    expect(matchAntigravitySaintHandledSlashCommand("/help\nmore")).toBe("help");
  });

  it("does not match other text", () => {
    for (const input of [
      undefined,
      "",
      "   ",
      "why is /usage slow?",
      "/usages",
      "/usage-report",
      "//usage",
      "usage",
      "/compact",
      "/contexts please",
    ]) {
      expect(matchAntigravitySaintHandledSlashCommand(input)).toBeUndefined();
    }
  });
});
