// FILE: antigravitySlashCommands.ts
// Purpose: Slash commands Saint answers itself in Antigravity threads, shared by the
//          web composer (which intercepts them) and the server adapters (which refuse
//          to forward them to Antigravity's model when they arrive by another path).
// Layer: Shared runtime utility
// Exports: ANTIGRAVITY_SAINT_HANDLED_SLASH_COMMANDS, matchAntigravitySaintHandledSlashCommand

/**
 * Commands Saint handles in the app for Antigravity threads. `agy acp` has no
 * local handler for these, so forwarding one sends it to the model as plain
 * text; Saint answers them from its own data instead.
 */
export const ANTIGRAVITY_SAINT_HANDLED_SLASH_COMMANDS = [
  "usage",
  "quota",
  "credits",
  "context",
  "mcp",
  "model",
  "config",
  "help",
] as const;

export type AntigravitySaintHandledSlashCommand =
  (typeof ANTIGRAVITY_SAINT_HANDLED_SLASH_COMMANDS)[number];

const ANTIGRAVITY_SAINT_HANDLED_SLASH_COMMAND_PATTERN = new RegExp(
  `^/(${ANTIGRAVITY_SAINT_HANDLED_SLASH_COMMANDS.join("|")})(?:\\s|$)`,
  "i",
);

/**
 * Return the command (lowercase, without the slash) when the trimmed input is
 * one of {@link ANTIGRAVITY_SAINT_HANDLED_SLASH_COMMANDS}, alone or followed by
 * whitespace and arguments (`/usage`, `/USAGE`, `/usage is slow`). Text that
 * does not start with the command (`why is /usage slow`, `/usages`) returns
 * `undefined`.
 */
export function matchAntigravitySaintHandledSlashCommand(
  input: string | undefined,
): AntigravitySaintHandledSlashCommand | undefined {
  if (!input) return undefined;
  const match = ANTIGRAVITY_SAINT_HANDLED_SLASH_COMMAND_PATTERN.exec(input.trim());
  return match?.[1]?.toLowerCase() as AntigravitySaintHandledSlashCommand | undefined;
}
