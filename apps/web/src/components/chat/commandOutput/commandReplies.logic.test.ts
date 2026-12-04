import { describe, expect, it } from "vitest";

import type { TimelineEntry } from "~/workLog";

import {
  deriveSlashCommandReplies,
  resolveAssistantReplyPresentation,
} from "./commandReplies.logic";

function message(id: string, role: "user" | "assistant", text: string): TimelineEntry {
  return {
    id,
    kind: "message",
    createdAt: "2026-12-04T05:00:00.000Z",
    message: { id, role, text, createdAt: "2026-12-04T05:00:00.000Z" },
  } as unknown as TimelineEntry;
}

describe("deriveSlashCommandReplies", () => {
  it("links each assistant reply to the slash command it answers", () => {
    const replies = deriveSlashCommandReplies([
      message("u1", "user", "/agents"),
      message("a1", "assistant", "The /agents wizard has been removed."),
      message("u2", "user", "thanks, now fix the bug"),
      message("a2", "assistant", "Done."),
    ]);
    expect(replies.get("a1")).toBe("agents");
    expect(replies.has("a2")).toBe(false);
  });
});

describe("resolveAssistantReplyPresentation", () => {
  it("keeps two-line command output as plain lines", () => {
    expect(resolveAssistantReplyPresentation("Line one\nLine two", "x")).toEqual({
      kind: "plain",
      text: "Line one\nLine two",
    });
  });

  it("renders recognized command replies as cards", () => {
    expect(
      resolveAssistantReplyPresentation("/status isn't available in this environment.", "status"),
    ).toEqual({ kind: "card", output: { kind: "unavailable", command: "status" } });
  });

  it("leaves markdown and model prose to markdown", () => {
    expect(resolveAssistantReplyPresentation("## Plan\n- one\n- two", "plan").kind).toBe(
      "markdown",
    );
    expect(resolveAssistantReplyPresentation("Done.\nI fixed it.", null).kind).toBe("markdown");
  });
});
