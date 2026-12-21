import fs from "node:fs";

const EXTERNAL_MCP_METHODS = new Set([
  "server.createExternalMcpIntegration",
  "server.listExternalMcpIntegrations",
  "server.refreshExternalMcpPairing",
]);
const PAIRING_CODE = /^syn_pair_v1_[A-Za-z0-9_-]{43}$/;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function samePath(a: string, b: string): boolean {
  if (a === b) return true;
  try {
    return fs.realpathSync(a) === fs.realpathSync(b);
  } catch {
    return false;
  }
}

// A stdio entry launches the server under test: the Rust binary, or the runtime plus
// the TypeScript entry. Only that exact prefix is replaced, so another command stays visible.
function comparableStdio(stdio: Record<string, unknown>, launcher: readonly string[]) {
  const { command, args } = stdio;
  const [program, ...prefix] = launcher;
  if (typeof command !== "string" || !Array.isArray(args) || program === undefined) return stdio;
  if (!samePath(command, program)) return stdio;
  if (prefix.some((part, i) => typeof args[i] !== "string" || !samePath(args[i], part)))
    return stdio;
  return { ...stdio, command: "<saint-server>", args: args.slice(prefix.length) };
}

function realOrSelf(part: string): string {
  try {
    return fs.realpathSync(part);
  } catch {
    return part;
  }
}

// `setupCommand` is the shell-quoted launcher followed by `mcp pair --code <code>`.
function comparableSetupCommand(command: string, launcher: readonly string[]): string {
  const quote = (part: string) => `'${part.replaceAll("'", "'\\''")}'`;
  for (const parts of [launcher, launcher.map(realOrSelf)]) {
    const prefix = `${parts.map(quote).join(" ")} `;
    if (command.startsWith(prefix)) {
      return `<saint-server> ${command.slice(prefix.length)}`.replace(
        /syn_pair_v1_[A-Za-z0-9_-]{43}/g,
        "<pairing-code>",
      );
    }
  }
  return command;
}

function comparableIntegration(value: unknown, launcher: readonly string[]): unknown {
  if (!isRecord(value)) return value;
  const next: Record<string, unknown> = { ...value };
  if (isRecord(next.stdio)) next.stdio = comparableStdio(next.stdio, launcher);
  if (typeof next.setupCommand === "string") {
    next.setupCommand = comparableSetupCommand(next.setupCommand, launcher);
  }
  if (typeof next.pairingCode === "string" && PAIRING_CODE.test(next.pairingCode)) {
    next.pairingCode = "<pairing-code>";
  }
  return next;
}

// Pairing codes are fresh secrets and the launcher is each server's own executable.
export function comparableExternalMcpExit(
  method: string,
  exit: unknown,
  launcher: readonly string[],
): unknown {
  if (!EXTERNAL_MCP_METHODS.has(method) || !isRecord(exit)) return exit;
  const { _tag: tag, value } = exit;
  if (tag !== "Success") return exit;
  if (Array.isArray(value)) {
    return { ...exit, value: value.map((item) => comparableIntegration(item, launcher)) };
  }
  if (!isRecord(value)) return exit;
  const next = comparableIntegration(value, launcher) as Record<string, unknown>;
  if ("integration" in next) next.integration = comparableIntegration(next.integration, launcher);
  return { ...exit, value: next };
}
