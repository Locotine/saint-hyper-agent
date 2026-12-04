// FILE: antigravitySlashGuard.ts
// Purpose: Server safety net that keeps Saint-handled slash commands away from
//          Antigravity's model in both Antigravity transports.
// Layer: Provider helper
//
// Saint's web composer answers /usage, /quota, /credits, /context, /mcp, /model,
// /config, and /help itself in Antigravity threads. They can still reach an
// adapter by other paths (CLI, MCP `saint_send_message`, queued turns):
//
// - ACP (`agy acp`): `session/prompt` has no local slash handler, so every one
//   of these would reach the model as plain text. The ACP adapter refuses all
//   of them (`antigravitySaintHandledSlashCommandIssue`).
// - Legacy print mode (`agy -p`): agy answers /usage, /quota, /model, /config,
//   and /help locally and reports /context and /mcp as unavailable, without a
//   model call. Saint shows that stdout as the turn's reply (the web renders it
//   as command cards), so those stay forwarded. The legacy adapter refuses only
//   what would reach the model (`antigravityPrintModeSlashCommandIssue`):
//   /credits, and any of these commands when Saint's prompt no longer starts
//   with the command (harness policy prefix, or the Windows prompt-file
//   fallback), because agy then sees ordinary text.

import {
  type AntigravitySaintHandledSlashCommand,
  matchAntigravitySaintHandledSlashCommand,
} from "@saint/shared/antigravitySlashCommands";

interface AntigravitySlashTurnInput {
  readonly input?: string | undefined;
  readonly attachments?: ReadonlyArray<unknown> | undefined;
}

/** Commands `agy -p` answers or rejects itself when the prompt starts with them. */
export const ANTIGRAVITY_PRINT_MODE_LOCAL_SLASH_COMMANDS: ReadonlySet<AntigravitySaintHandledSlashCommand> =
  new Set<AntigravitySaintHandledSlashCommand>([
    "usage",
    "quota",
    "model",
    "config",
    "help",
    "context",
    "mcp",
  ]);

function matchSlashTurn(
  input: AntigravitySlashTurnInput,
): AntigravitySaintHandledSlashCommand | undefined {
  // A command with attachments is a real request about those files.
  if (input.attachments && input.attachments.length > 0) return undefined;
  return matchAntigravitySaintHandledSlashCommand(input.input);
}

function slashCommandIssue(command: AntigravitySaintHandledSlashCommand): string {
  return `Saint handles /${command} in the app; it is not sent to Antigravity's model. Run it from Saint's composer.`;
}

/**
 * ACP transport: return a validation issue when a turn is exactly a
 * Saint-handled slash command (optionally with arguments) and has no attachments.
 */
export function antigravitySaintHandledSlashCommandIssue(
  input: AntigravitySlashTurnInput,
): string | undefined {
  const command = matchSlashTurn(input);
  return command ? slashCommandIssue(command) : undefined;
}

/**
 * Legacy print transport: like {@link antigravitySaintHandledSlashCommandIssue},
 * but lets through commands agy handles locally as long as the CLI prompt still
 * starts with the command (`promptForwardedVerbatim`).
 */
export function antigravityPrintModeSlashCommandIssue(
  input: AntigravitySlashTurnInput,
  options: { readonly promptForwardedVerbatim: boolean },
): string | undefined {
  const command = matchSlashTurn(input);
  if (!command) return undefined;
  if (options.promptForwardedVerbatim && ANTIGRAVITY_PRINT_MODE_LOCAL_SLASH_COMMANDS.has(command)) {
    return undefined;
  }
  return slashCommandIssue(command);
}
