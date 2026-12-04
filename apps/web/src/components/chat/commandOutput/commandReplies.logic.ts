// FILE: commandReplies.logic.ts
// Purpose: Decide how a settled assistant reply renders: as a command card, as plain
//          command output that keeps its lines, or as ordinary markdown.
// Layer: Pure chat transcript logic
// Rules:
//   - A reply that follows a user message starting with `/command` is command output. It
//     becomes a card when recognized; otherwise, unless it is authored markdown, it renders
//     as plain output (line breaks kept even for two lines, `•` lines as a list, tab rows
//     as a table).
//   - Without that link, only the unmistakable `/usage` report becomes a card, and only
//     text that already reads as a multi-line plain report keeps its lines.
//   - Everything else is model prose and keeps the normal markdown rendering.

import { parseClaudeUsageReport } from "~/lib/claudeUsageReport";
import {
  classifyCommandOutput,
  formatPlainCommandOutput,
  type CommandOutput,
} from "~/lib/commandOutput";
import { hasMarkdownSyntax, isPlainTextLineReport } from "~/lib/plainTextReport";
import type { TimelineEntry } from "~/workLog";

const SLASH_PROMPT = /^\/([\w:-]+)(?:\s|$)/;

/** Assistant message id → the slash command (without `/`) of the user message it answers. */
export function deriveSlashCommandReplies(
  entries: ReadonlyArray<TimelineEntry>,
): ReadonlyMap<string, string> {
  const replies = new Map<string, string>();
  let command: string | null = null;
  for (const entry of entries) {
    if (entry.kind !== "message") continue;
    if (entry.message.role === "user") {
      command = SLASH_PROMPT.exec(entry.message.text.trim())?.[1] ?? null;
      continue;
    }
    if (entry.message.role === "assistant" && command !== null) {
      replies.set(entry.message.id, command);
    }
  }
  return replies;
}

export type AssistantReplyPresentation =
  | { readonly kind: "card"; readonly output: CommandOutput }
  | { readonly kind: "plain"; readonly text: string }
  | { readonly kind: "markdown" };

const MARKDOWN: AssistantReplyPresentation = { kind: "markdown" };

export function resolveAssistantReplyPresentation(
  text: string,
  slashCommand: string | null,
): AssistantReplyPresentation {
  if (slashCommand !== null) {
    const output = classifyCommandOutput(text);
    if (output) return { kind: "card", output };
    return hasMarkdownSyntax(text)
      ? MARKDOWN
      : { kind: "plain", text: formatPlainCommandOutput(text) };
  }
  const usage = parseClaudeUsageReport(text);
  if (usage) return { kind: "card", output: { kind: "usage", report: usage } };
  return isPlainTextLineReport(text)
    ? { kind: "plain", text: formatPlainCommandOutput(text) }
    : MARKDOWN;
}
