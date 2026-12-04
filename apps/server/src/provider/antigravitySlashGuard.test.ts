import { describe, expect, it } from "vitest";

import {
  antigravityPrintModeSlashCommandIssue,
  antigravitySaintHandledSlashCommandIssue,
} from "./antigravitySlashGuard.ts";

const attachment = { type: "file", id: "a", name: "notes.md" };

describe("antigravitySaintHandledSlashCommandIssue", () => {
  it("refuses Saint-handled commands without attachments", () => {
    expect(antigravitySaintHandledSlashCommandIssue({ input: "/Context" })).toBe(
      "Saint handles /context in the app; it is not sent to Antigravity's model. Run it from Saint's composer.",
    );
    expect(antigravitySaintHandledSlashCommandIssue({ input: "/usage", attachments: [] })).toBe(
      "Saint handles /usage in the app; it is not sent to Antigravity's model. Run it from Saint's composer.",
    );
  });

  it("forwards text that is not a Saint-handled command, or that carries attachments", () => {
    expect(antigravitySaintHandledSlashCommandIssue({ input: "why is /usage slow?" })).toBe(
      undefined,
    );
    expect(antigravitySaintHandledSlashCommandIssue({ input: "/compact" })).toBe(undefined);
    expect(
      antigravitySaintHandledSlashCommandIssue({ input: "/help", attachments: [attachment] }),
    ).toBe(undefined);
  });
});

describe("antigravityPrintModeSlashCommandIssue", () => {
  it("forwards agy-local commands only when the prompt reaches agy verbatim", () => {
    for (const input of ["/usage", "/quota", "/model x", "/config", "/help", "/context", "/mcp"]) {
      expect(
        antigravityPrintModeSlashCommandIssue({ input }, { promptForwardedVerbatim: true }),
      ).toBe(undefined);
      expect(
        antigravityPrintModeSlashCommandIssue({ input }, { promptForwardedVerbatim: false }),
      ).toContain("it is not sent to Antigravity's model");
    }
  });

  it("always refuses /credits, which agy print mode does not answer locally", () => {
    expect(
      antigravityPrintModeSlashCommandIssue(
        { input: "/credits" },
        { promptForwardedVerbatim: true },
      ),
    ).toContain("Saint handles /credits");
  });
});
