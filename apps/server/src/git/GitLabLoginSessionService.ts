// FILE: GitLabLoginSessionService.ts
// Purpose: In-memory, per-ClientScope manager for ephemeral `gitlab-login` sessions on remote hosts,
//          plus a loopback dynamic `git` shim so running terminals/agents pick up re-login tokens live.
// Layer: Server git authentication support

import type { ChildProcess } from "node:child_process";
import { randomBytes, timingSafeEqual } from "node:crypto";
import { EventEmitter } from "node:events";
import { chmod, mkdir, rm, writeFile } from "node:fs/promises";
import http, { type Server as HttpServer } from "node:http";
import os from "node:os";
import path from "node:path";
import type { Readable } from "node:stream";

import type { GitLabAuthEvent, GitLabAuthPendingFlow, GitLabAuthStatus } from "@saint/contracts";
import { spawnProcess } from "@saint/shared/processRuntime";

import type { ClientScope } from "../clientScope.ts";

const DEFAULT_SESSION_TTL_MS = 2 * 60 * 60 * 1000; // 2 hours (matches gitlab-login policy)
const DISCONNECT_LOGOUT_GRACE_MS = 60_000;
const LOGIN_TIMEOUT_MS = 10 * 60 * 1000;
const LOGOUT_TIMEOUT_MS = 15_000;
const STATUS_TIMEOUT_MS = 10_000;
const MAX_RAW_OUTPUT_CHARS = 4096;

export const SAINT_GITLAB_SHIM_URL_ENV = "SAINT_GITLAB_SHIM_URL";
export const SAINT_GITLAB_SHIM_TOKEN_ENV = "SAINT_GITLAB_SHIM_TOKEN";
export const SAINT_GITLAB_SHIM_SCOPE_ENV = "SAINT_GITLAB_SHIM_SCOPE";
export const SAINT_GITLAB_SHIM_BIN_DIR_ENV = "SAINT_GITLAB_SHIM_BIN_DIR";

export const SAINT_GITLAB_SHIM_ENV_KEYS = [
  SAINT_GITLAB_SHIM_URL_ENV,
  SAINT_GITLAB_SHIM_TOKEN_ENV,
  SAINT_GITLAB_SHIM_SCOPE_ENV,
  SAINT_GITLAB_SHIM_BIN_DIR_ENV,
] as const;

const IGNORED_SHELL_ENV_KEYS = new Set([
  "_",
  "_before",
  "_out",
  "SHLVL",
  "PWD",
  "OLDPWD",
  "RANDOM",
  "LINENO",
  "SECONDS",
  "SAINT_GITLAB_LOGIN_BIN",
]);

function scopeKey(scope: ClientScope): string {
  return scope ?? "__local__";
}

export function normalizeGitLabUrl(
  raw: string | null | undefined,
): { readonly url: string; readonly host: string } | null {
  const trimmed = raw?.trim();
  if (!trimmed) return null;
  const candidate = /^https?:\/\//i.test(trimmed) ? trimmed : `https://${trimmed}`;
  try {
    const parsed = new URL(candidate);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    if (!parsed.hostname) return null;
    return {
      url: parsed.origin,
      host: parsed.host,
    };
  } catch {
    return null;
  }
}

function appendCapped(existing: string, chunk: string): string {
  const combined = existing + chunk;
  if (combined.length <= MAX_RAW_OUTPUT_CHARS) return combined;
  return combined.slice(combined.length - MAX_RAW_OUTPUT_CHARS);
}

function shellQuote(value: string): string {
  return `'${value.replaceAll("'", `'\\''`)}'`;
}

function safeTokenEquals(a: string, b: string): boolean {
  const bufA = Buffer.from(a, "utf8");
  const bufB = Buffer.from(b, "utf8");
  if (bufA.length !== bufB.length) return false;
  return timingSafeEqual(bufA, bufB);
}

/**
 * Extracts a verification URL and device/user code from `gitlab-login login` output.
 * Intentionally permissive so both Vietnamese and English prompts are parsed reliably.
 */
export function parseGitLabDevicePrompt(rawOutput: string): {
  readonly verificationUrl: string | null;
  readonly userCode: string | null;
} {
  const urlMatch = rawOutput.match(/https?:\/\/[^\s"'<>()]+/i);
  const verificationUrl = urlMatch ? urlMatch[0].replace(/[.,;:]+$/u, "") : null;

  const labeledCodeMatch = rawOutput.match(
    /(?:mã(?:\s+xác\s+(?:nhận|thực))?|user\s*code|code)\s*[:=]\s*([A-Z0-9][A-Z0-9-]{3,19})/i,
  );
  if (labeledCodeMatch?.[1]) {
    return { verificationUrl, userCode: labeledCodeMatch[1].trim() };
  }

  const dashedCodeMatch = rawOutput.match(/\b([A-Z0-9]{4}-[A-Z0-9]{4})\b/);
  if (dashedCodeMatch?.[1]) {
    return { verificationUrl, userCode: dashedCodeMatch[1] };
  }

  return { verificationUrl, userCode: null };
}

/**
 * Parses an expiry timestamp from `gitlab-login` output (e.g. "tới 16:30", "until 16:30",
 * or an ISO-8601 timestamp). Falls back to `nowMs + 2h` when no explicit time is found.
 */
export function parseGitLabExpiryIso(text: string, nowMs = Date.now()): string {
  const isoMatch = text.match(
    /\b(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}(?::\d{2})?(?:Z|[+-]\d{2}:?\d{2})?)\b/,
  );
  if (isoMatch?.[1]) {
    const parsed = Date.parse(isoMatch[1]);
    if (Number.isFinite(parsed)) {
      return new Date(parsed).toISOString();
    }
  }

  const hhmmMatch = text.match(/(?:tới|đến|until|expires?(?:\s+at)?)\s+(\d{1,2}):(\d{2})\b/i);
  if (hhmmMatch?.[1] && hhmmMatch[2]) {
    const hours = Number.parseInt(hhmmMatch[1], 10);
    const minutes = Number.parseInt(hhmmMatch[2], 10);
    if (hours >= 0 && hours <= 23 && minutes >= 0 && minutes <= 59) {
      const candidate = new Date(nowMs);
      candidate.setHours(hours, minutes, 0, 0);
      if (candidate.getTime() <= nowMs - 60_000) {
        candidate.setDate(candidate.getDate() + 1);
      }
      return candidate.toISOString();
    }
  }

  return new Date(nowMs + DEFAULT_SESSION_TTL_MS).toISOString();
}

export function isGitLabSessionExpiredError(message: string): boolean {
  const normalized = message.toLowerCase();
  return (
    normalized.includes("phiên gitlab hết hạn") ||
    normalized.includes("gitlab-login") ||
    (normalized.includes("gitlab") &&
      (normalized.includes("session expired") ||
        normalized.includes("authentication failed") ||
        normalized.includes("http basic: access denied")))
  );
}

interface ActiveLoginProcess {
  readonly child: ChildProcess;
  readonly startedAt: string;
  rawOutput: string;
  verificationUrl: string | null;
  userCode: string | null;
  cancelled: boolean;
  timeoutHandle: ReturnType<typeof setTimeout> | null;
}

interface ScopeSessionState {
  envDelta: Record<string, string>;
  knownKeys: Set<string>;
  envVersion: number;
  expired: boolean;
  expiresAt: string | null;
  gitlabUrl: string | null;
  statusText: string | null;
  lastError: string | null;
  pending: ActiveLoginProcess | null;
  expiryTimer: ReturnType<typeof setTimeout> | null;
  disconnectTimer: ReturnType<typeof setTimeout> | null;
  activeConnections: number;
}

interface ShimRuntime {
  readonly server: HttpServer;
  readonly url: string;
  readonly token: string;
  readonly binDir: string;
}

export interface GitLabLoginSessionStoreOptions {
  readonly command?: string;
  readonly spawnImpl?: typeof spawnProcess;
  readonly now?: () => number;
  readonly onSessionChanged?: (scope: ClientScope) => void;
  readonly shimBaseDir?: string;
}

// Writes the env delta JSON exclusively to FD 3 so secret tokens never touch stdout or stderr.
const LOGIN_WRAPPER_SCRIPT = `
_before=$(node -e 'process.stdout.write(JSON.stringify(process.env))')
_out="$("$SAINT_GITLAB_LOGIN_BIN" login)"
_rc=$?
if [ "$_rc" -ne 0 ]; then
  exit "$_rc"
fi
eval "$_out"
_before="$_before" node -e '
  const fs = require("node:fs");
  const before = JSON.parse(process.env._before || "{}");
  const ignored = new Set(["_","_before","_out","SHLVL","PWD","OLDPWD","RANDOM","LINENO","SECONDS","SAINT_GITLAB_LOGIN_BIN"]);
  const delta = {};
  for (const [k, v] of Object.entries(process.env)) {
    if (ignored.has(k) || v === undefined) continue;
    if (before[k] !== v) delta[k] = v;
  }
  fs.writeSync(3, JSON.stringify(delta) + "\\n");
'
`;

const LOGOUT_WRAPPER_SCRIPT = `
_out="$("$SAINT_GITLAB_LOGIN_BIN" logout)"
_rc=$?
if [ "$_rc" -eq 0 ] && [ -n "$_out" ]; then
  eval "$_out"
fi
exit "$_rc"
`;

function buildDynamicShimRunnerSource(shimDir: string): string {
  return `import cp from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";

const SHIM_DIR = ${JSON.stringify(shimDir)};
const COMMAND_NAME = process.argv[2] || "git";
const COMMAND_ARGS = process.argv.slice(3);

function findRealBinary(commandName, pathValue) {
  const entries = (pathValue || "").split(path.delimiter).filter(Boolean);
  const exeName = path.delimiter === ";" ? commandName + ".exe" : commandName;
  for (const entry of entries) {
    const resolved = path.resolve(entry);
    if (resolved === SHIM_DIR) continue;
    const candidate = path.join(resolved, exeName);
    try {
      fs.accessSync(candidate, fs.constants.X_OK);
      return candidate;
    } catch {
      // keep searching
    }
  }
  return commandName;
}

function fetchDynamicEnv(url, token, scope) {
  return new Promise((resolve) => {
    if (!url || !token) {
      resolve({ env: {}, unsetKeys: [] });
      return;
    }
    try {
      const req = http.get(
        url,
        {
          headers: {
            Authorization: "Bearer " + token,
            ...(scope ? { "X-Saint-Client-Scope": scope } : {}),
          },
          timeout: 1500,
        },
        (res) => {
          if (res.statusCode !== 200) {
            res.resume();
            resolve({ env: {}, unsetKeys: [] });
            return;
          }
          let body = "";
          res.setEncoding("utf8");
          res.on("data", (chunk) => {
            body += chunk;
          });
          res.on("end", () => {
            try {
              const parsed = JSON.parse(body);
              resolve({
                env: parsed && typeof parsed.env === "object" && parsed.env ? parsed.env : {},
                unsetKeys: Array.isArray(parsed?.unsetKeys) ? parsed.unsetKeys : [],
              });
            } catch {
              resolve({ env: {}, unsetKeys: [] });
            }
          });
        },
      );
      req.on("timeout", () => {
        req.destroy();
        resolve({ env: {}, unsetKeys: [] });
      });
      req.on("error", () => resolve({ env: {}, unsetKeys: [] }));
    } catch {
      resolve({ env: {}, unsetKeys: [] });
    }
  });
}

const url = process.env.${SAINT_GITLAB_SHIM_URL_ENV};
const token = process.env.${SAINT_GITLAB_SHIM_TOKEN_ENV};
const scope = process.env.${SAINT_GITLAB_SHIM_SCOPE_ENV} || "";
const dynamic = await fetchDynamicEnv(url, token, scope);

const nextEnv = { ...process.env };
for (const key of dynamic.unsetKeys) {
  if (typeof key === "string") delete nextEnv[key];
}
for (const [key, value] of Object.entries(dynamic.env)) {
  if (typeof value === "string") nextEnv[key] = value;
}

const realBin = findRealBinary(COMMAND_NAME, nextEnv.PATH);
const result = cp.spawnSync(realBin, COMMAND_ARGS, {
  stdio: "inherit",
  env: nextEnv,
});
if (result.signal) {
  process.kill(process.pid, result.signal);
}
process.exit(result.status ?? 1);
`;
}

export class GitLabLoginSessionStore {
  private readonly command: string;
  private readonly spawnImpl: typeof spawnProcess;
  private readonly now: () => number;
  private readonly shimBaseDir: string | null;
  private readonly onSessionChangedListeners = new Set<(scope: ClientScope) => void>();
  private readonly emitter = new EventEmitter();
  private readonly scopes = new Map<string, ScopeSessionState>();
  private availableCache: boolean | null = null;
  private shimRuntime: ShimRuntime | null = null;
  private shimInitPromise: Promise<ShimRuntime | null> | null = null;

  constructor(options?: GitLabLoginSessionStoreOptions) {
    this.command = options?.command ?? "gitlab-login";
    this.spawnImpl = options?.spawnImpl ?? spawnProcess;
    this.now = options?.now ?? (() => Date.now());
    this.shimBaseDir = options?.shimBaseDir ?? null;
    if (options?.onSessionChanged) {
      this.onSessionChangedListeners.add(options.onSessionChanged);
    }
  }

  onSessionChanged(listener: (scope: ClientScope) => void): () => void {
    this.onSessionChangedListeners.add(listener);
    return () => {
      this.onSessionChangedListeners.delete(listener);
    };
  }

  subscribe(scope: ClientScope, listener: (event: GitLabAuthEvent) => void): () => void {
    const channel = `status:${scopeKey(scope)}`;
    this.emitter.on(channel, listener);
    return () => {
      this.emitter.off(channel, listener);
    };
  }

  /**
   * Returns the current in-memory env delta for `scope`, or an empty object if unauthenticated
   * or expired. Never mutates `process.env`.
   */
  getEnv(scope: ClientScope): Readonly<Record<string, string>> {
    const state = this.scopes.get(scopeKey(scope));
    if (!state) return {};
    if (state.expiresAt) {
      const expiresMs = Date.parse(state.expiresAt);
      if (Number.isFinite(expiresMs) && expiresMs <= this.now()) {
        this.markExpired(scope, "GitLab session has expired.");
        return {};
      }
    }
    return state.envDelta;
  }

  /**
   * Returns the active env delta when exactly one scope is authenticated on this server
   * (the standard case when each desktop has its own remote server/tmux). Returns `{}`
   * when zero or multiple distinct scopes are authenticated to prevent cross-user leakage.
   */
  getSoleActiveEnv(): Readonly<Record<string, string>> {
    const resolved = this.resolveSoleActiveScope();
    return resolved ? resolved.env : {};
  }

  private resolveSoleActiveScope(): {
    readonly scope: ClientScope;
    readonly env: Readonly<Record<string, string>>;
    readonly knownKeys: ReadonlyArray<string>;
    readonly version: number;
  } | null {
    let matched: {
      readonly scope: ClientScope;
      readonly env: Readonly<Record<string, string>>;
      readonly knownKeys: ReadonlyArray<string>;
      readonly version: number;
    } | null = null;
    for (const [key, state] of this.scopes.entries()) {
      const scope: ClientScope = key === "__local__" ? null : key;
      const env = this.getEnv(scope);
      const hasEnv = Object.keys(env).length > 0;
      const hasKnown = state.knownKeys.size > 0;
      if (!hasEnv && !hasKnown) continue;
      if (matched !== null) {
        return null;
      }
      matched = { scope, env, knownKeys: [...state.knownKeys], version: state.envVersion };
    }
    return matched;
  }

  private resolveShimPayload(rawScope: string | undefined): {
    readonly env: Readonly<Record<string, string>>;
    readonly unsetKeys: ReadonlyArray<string>;
    readonly version: number;
  } {
    if (rawScope && rawScope.trim().length > 0) {
      const scope: ClientScope = rawScope === "__local__" ? null : rawScope;
      const env = this.getEnv(scope);
      const state = this.scopes.get(scopeKey(scope));
      const unsetKeys = state ? [...state.knownKeys].filter((k) => !Object.hasOwn(env, k)) : [];
      return { env, unsetKeys, version: state?.envVersion ?? 0 };
    }
    const sole = this.resolveSoleActiveScope();
    if (sole) {
      const unsetKeys = sole.knownKeys.filter((k) => !Object.hasOwn(sole.env, k));
      return { env: sole.env, unsetKeys, version: sole.version };
    }
    return { env: {}, unsetKeys: [], version: 0 };
  }

  /**
   * Marks the client's session as expired (e.g. after TTL elapses or git reports
   * "phiên GitLab hết hạn"), clearing stale tokens from RAM without interrupting
   * running remote sessions, terminals, or WebSocket connections.
   */
  markExpired(scope: ClientScope, reason = "GitLab session has expired."): void {
    const state = this.scopes.get(scopeKey(scope));
    if (!state) return;
    const hadSession = Object.keys(state.envDelta).length > 0;
    const changed = hadSession || !state.expired || state.statusText !== reason;
    state.envDelta = {};
    if (hadSession) {
      state.envVersion += 1;
    }
    state.expiresAt = null;
    state.expired = true;
    state.statusText = reason;
    if (state.expiryTimer) {
      clearTimeout(state.expiryTimer);
      state.expiryTimer = null;
    }
    if (hadSession) {
      this.notifySessionChanged(scope);
    }
    if (changed) {
      this.emitStatus(scope, this.availableCache ?? true, state);
    }
  }

  /**
   * Starts the loopback dynamic git shim server and writes the private shim executable
   * when `gitlab-login` is available on the host. Safe to call repeatedly.
   */
  async ensureShimReady(): Promise<ShimRuntime | null> {
    if (path.delimiter === ";") return null;
    if (this.shimRuntime) return this.shimRuntime;
    if (this.shimInitPromise) return this.shimInitPromise;

    this.shimInitPromise = (async () => {
      const available = await this.isAvailable();
      if (!available) return null;

      const token = randomBytes(32).toString("hex");
      const baseRoot =
        this.shimBaseDir ??
        path.join(
          os.tmpdir(),
          `saint-gitlab-git-shim-${process.pid}-${randomBytes(4).toString("hex")}`,
        );
      const binDir = path.resolve(baseRoot);
      await mkdir(binDir, { recursive: true, mode: 0o700 });

      const runnerPath = path.join(binDir, "git-shim.mjs");
      const gitWrapperPath = path.join(binDir, "git");
      const cliWrapperPath = path.join(binDir, "gitlab-login");
      const glabWrapperPath = path.join(binDir, "glab");
      await writeFile(runnerPath, buildDynamicShimRunnerSource(binDir), { mode: 0o600 });
      await writeFile(
        gitWrapperPath,
        `#!/bin/sh\nexec ${shellQuote(process.execPath)} ${shellQuote(runnerPath)} git "$@"\n`,
        { mode: 0o700 },
      );
      await chmod(gitWrapperPath, 0o700);
      await writeFile(
        cliWrapperPath,
        `#!/bin/sh\nexec ${shellQuote(process.execPath)} ${shellQuote(runnerPath)} gitlab-login "$@"\n`,
        { mode: 0o700 },
      );
      await chmod(cliWrapperPath, 0o700);
      await writeFile(
        glabWrapperPath,
        `#!/bin/sh\nexec ${shellQuote(process.execPath)} ${shellQuote(runnerPath)} glab "$@"\n`,
        { mode: 0o700 },
      );
      await chmod(glabWrapperPath, 0o700);

      const server = http.createServer((req, res) => {
        const auth = req.headers.authorization ?? "";
        const expected = `Bearer ${token}`;
        const parsedUrl = new URL(req.url ?? "/", "http://127.0.0.1");
        const pathname = parsedUrl.pathname;
        if (
          req.method !== "GET" ||
          (pathname !== "/env" && pathname !== "/shell-env") ||
          !safeTokenEquals(auth, expected)
        ) {
          res.writeHead(403, { "Content-Type": "application/json" });
          res.end('{"error":"forbidden"}');
          return;
        }

        const scopeHeader = req.headers["x-saint-client-scope"];
        const rawScope = Array.isArray(scopeHeader) ? scopeHeader[0] : scopeHeader;
        const payload = this.resolveShimPayload(rawScope);

        if (pathname === "/shell-env") {
          const sinceRaw = parsedUrl.searchParams.get("since");
          const sinceVersion = sinceRaw !== null ? Number.parseInt(sinceRaw, 10) : Number.NaN;
          if (Number.isFinite(sinceVersion) && sinceVersion === payload.version) {
            res.writeHead(204, { "Cache-Control": "no-store" });
            res.end();
            return;
          }
          const lines: string[] = [];
          for (const key of payload.unsetKeys) {
            if (/^[A-Za-z_][A-Za-z0-9_]*$/u.test(key)) {
              lines.push(`unset ${key}`);
            }
          }
          for (const [key, value] of Object.entries(payload.env)) {
            if (/^[A-Za-z_][A-Za-z0-9_]*$/u.test(key)) {
              lines.push(`export ${key}=${shellQuote(value)}`);
            }
          }
          lines.push(`_SAINT_GITLAB_ENV_VER=${payload.version}`);
          res.writeHead(200, {
            "Content-Type": "text/plain; charset=utf-8",
            "Cache-Control": "no-store",
          });
          res.end(`${lines.join("\n")}\n`);
          return;
        }

        res.writeHead(200, {
          "Content-Type": "application/json",
          "Cache-Control": "no-store",
        });
        res.end(JSON.stringify(payload));
      });

      await new Promise<void>((resolve, reject) => {
        server.once("error", reject);
        server.listen(0, "127.0.0.1", () => {
          server.off("error", reject);
          resolve();
        });
      });

      const address = server.address();
      if (!address || typeof address === "string") {
        server.close();
        return null;
      }
      server.unref();

      const runtime: ShimRuntime = {
        server,
        url: `http://127.0.0.1:${address.port}/env`,
        token,
        binDir,
      };
      this.shimRuntime = runtime;
      return runtime;
    })();

    const result = await this.shimInitPromise;
    if (!result) {
      this.shimInitPromise = null;
    }
    return result;
  }

  /**
   * Synchronously returns the dynamic `git` shim PATH + capability env vars if the shim
   * is already initialized, so running terminals and Claude/Codex sessions pick up re-logged-in
   * GitLab tokens live without restarting.
   */
  getShimEnv(scope: ClientScope, existingPath: string | undefined): Record<string, string> {
    const runtime = this.shimRuntime;
    if (!runtime) return {};
    const pathEntries = (existingPath ?? "").split(path.delimiter).filter(Boolean);
    const nextPath = pathEntries.includes(runtime.binDir)
      ? (existingPath ?? runtime.binDir)
      : pathEntries.length > 0
        ? `${runtime.binDir}${path.delimiter}${existingPath}`
        : runtime.binDir;
    return {
      PATH: nextPath,
      [SAINT_GITLAB_SHIM_URL_ENV]: runtime.url,
      [SAINT_GITLAB_SHIM_TOKEN_ENV]: runtime.token,
      [SAINT_GITLAB_SHIM_SCOPE_ENV]: scope ?? "",
      [SAINT_GITLAB_SHIM_BIN_DIR_ENV]: runtime.binDir,
    };
  }

  async isAvailable(): Promise<boolean> {
    if (this.availableCache !== null) {
      return this.availableCache;
    }
    const available = await new Promise<boolean>((resolve) => {
      try {
        const child = this.spawnImpl(
          "sh",
          ["-c", `command -v "$1" >/dev/null 2>&1`, "_", this.command],
          {
            stdio: "ignore",
          },
        );
        child.once("error", () => resolve(false));
        child.once("close", (code) => resolve(code === 0));
      } catch {
        resolve(false);
      }
    });
    this.availableCache = available;
    if (available) {
      void this.ensureShimReady().catch(() => undefined);
    }
    return available;
  }

  async getStatus(scope: ClientScope): Promise<GitLabAuthStatus> {
    const available = await this.isAvailable();
    if (available) {
      await this.ensureShimReady().catch(() => undefined);
    }
    const state = this.getOrCreateScope(scope);
    this.getEnv(scope);
    return this.buildStatusSnapshot(available, state);
  }

  async startLogin(
    scope: ClientScope,
    options?: { readonly gitlabUrl?: string | null },
  ): Promise<GitLabAuthStatus> {
    const available = await this.isAvailable();
    const state = this.getOrCreateScope(scope);
    if (!available) {
      state.lastError = `Command "${this.command}" is not installed on this host.`;
      return this.emitStatus(scope, available, state);
    }
    await this.ensureShimReady().catch(() => undefined);

    if (state.pending) {
      return this.buildStatusSnapshot(available, state);
    }

    const rawGitLabUrl = options?.gitlabUrl?.trim() ?? "";
    const normalizedGitLab = rawGitLabUrl ? normalizeGitLabUrl(rawGitLabUrl) : null;
    if (rawGitLabUrl && !normalizedGitLab) {
      state.lastError =
        "Invalid GitLab URL. Enter an http:// or https:// URL (e.g. https://gitlab.example.com).";
      return this.emitStatus(scope, available, state);
    }
    if (normalizedGitLab) {
      state.gitlabUrl = normalizedGitLab.url;
    }

    // Preserve any existing active envDelta during re-login until the new flow succeeds
    // so running remote operations are never disrupted if the user cancels or times out,
    // and pass existing envDelta into `gitlab-login login` so it can revoke the prior token.
    state.lastError = null;
    const startedAt = new Date(this.now()).toISOString();
    const loginEnv: NodeJS.ProcessEnv = {
      ...process.env,
      ...state.envDelta,
      SAINT_GITLAB_LOGIN_BIN: this.command,
      ...(normalizedGitLab
        ? {
            GITLAB_URL: normalizedGitLab.url,
            GITLAB_HOST: normalizedGitLab.host,
          }
        : {}),
    };
    delete loginEnv.CLAUDECODE;
    const child = this.spawnImpl("sh", ["-c", LOGIN_WRAPPER_SCRIPT], {
      env: loginEnv,
      stdio: ["ignore", "pipe", "pipe", "pipe"],
    });

    const pending: ActiveLoginProcess = {
      child,
      startedAt,
      rawOutput: "",
      verificationUrl: null,
      userCode: null,
      cancelled: false,
      timeoutHandle: null,
    };
    state.pending = pending;

    let deltaStreamText = "";
    const fd3 = child.stdio[3] as Readable | null | undefined;
    fd3?.setEncoding("utf8");
    fd3?.on("data", (chunk: string) => {
      deltaStreamText += chunk;
    });

    const handlePromptChunk = (chunk: Buffer | string) => {
      const text = typeof chunk === "string" ? chunk : chunk.toString("utf8");
      if (!text) return;
      pending.rawOutput = appendCapped(pending.rawOutput, text);
      const parsed = parseGitLabDevicePrompt(pending.rawOutput);
      const changed =
        parsed.verificationUrl !== pending.verificationUrl || parsed.userCode !== pending.userCode;
      pending.verificationUrl = parsed.verificationUrl ?? pending.verificationUrl;
      pending.userCode = parsed.userCode ?? pending.userCode;
      if (pending.verificationUrl && !state.gitlabUrl) {
        const inferred = normalizeGitLabUrl(pending.verificationUrl);
        if (inferred) {
          state.gitlabUrl = inferred.url;
        }
      }
      if (changed || pending.rawOutput.length <= text.length) {
        this.emitStatus(scope, true, state);
      }
    };

    child.stderr?.on("data", handlePromptChunk);
    child.stdout?.on("data", handlePromptChunk);

    pending.timeoutHandle = setTimeout(() => {
      if (state.pending !== pending) return;
      pending.cancelled = true;
      state.lastError = "Timed out waiting for GitLab authorization.";
      try {
        child.kill("SIGTERM");
      } catch {
        // ignore
      }
      state.pending = null;
      this.emitStatus(scope, true, state);
    }, LOGIN_TIMEOUT_MS);

    child.once("error", (error) => {
      if (state.pending !== pending) return;
      if (pending.timeoutHandle) clearTimeout(pending.timeoutHandle);
      state.pending = null;
      state.lastError = error instanceof Error ? error.message : String(error);
      this.emitStatus(scope, true, state);
    });

    child.once("close", (code) => {
      if (pending.timeoutHandle) clearTimeout(pending.timeoutHandle);
      if (state.pending === pending) {
        state.pending = null;
      }
      if (pending.cancelled) {
        this.emitStatus(scope, true, state);
        return;
      }

      const capturedDelta = parseEnvDeltaJson(deltaStreamText);
      if (code === 0 && capturedDelta && Object.keys(capturedDelta).length > 0) {
        void this.finalizeLogin(scope, state, capturedDelta, pending.rawOutput);
      } else {
        state.lastError =
          pending.rawOutput.trim() || `gitlab-login exited with code ${code ?? "unknown"}.`;
        this.emitStatus(scope, true, state);
      }
    });

    return this.emitStatus(scope, available, state);
  }

  async cancelLogin(scope: ClientScope): Promise<GitLabAuthStatus> {
    const available = await this.isAvailable();
    const state = this.getOrCreateScope(scope);
    const pending = state.pending;
    if (pending) {
      pending.cancelled = true;
      if (pending.timeoutHandle) clearTimeout(pending.timeoutHandle);
      state.pending = null;
      try {
        pending.child.kill("SIGTERM");
      } catch {
        // ignore
      }
    }
    return this.emitStatus(scope, available, state);
  }

  async logout(scope: ClientScope): Promise<GitLabAuthStatus> {
    const available = await this.isAvailable();
    const state = this.getOrCreateScope(scope);
    if (state.pending) {
      await this.cancelLogin(scope);
    }

    const existingEnv = { ...state.envDelta };
    this.clearSessionMemory(scope, state, null);

    if (available && Object.keys(existingEnv).length > 0) {
      await this.runRemoteLogout(existingEnv);
    }

    return this.emitStatus(scope, available, state);
  }

  noteClientConnected(scope: ClientScope): void {
    const state = this.getOrCreateScope(scope);
    state.activeConnections += 1;
    if (state.disconnectTimer) {
      clearTimeout(state.disconnectTimer);
      state.disconnectTimer = null;
    }
  }

  noteClientDisconnected(scope: ClientScope): void {
    const state = this.scopes.get(scopeKey(scope));
    if (!state) return;
    state.activeConnections = Math.max(0, state.activeConnections - 1);
    if (state.activeConnections === 0 && Object.keys(state.envDelta).length > 0) {
      if (state.disconnectTimer) clearTimeout(state.disconnectTimer);
      state.disconnectTimer = setTimeout(() => {
        state.disconnectTimer = null;
        if (state.activeConnections === 0) {
          void this.logout(scope);
        }
      }, DISCONNECT_LOGOUT_GRACE_MS);
    }
  }

  async disposeAll(): Promise<void> {
    const keys = [...this.scopes.keys()];
    await Promise.all(
      keys.map((key) => this.logout(key === "__local__" ? null : key).catch(() => undefined)),
    );
    const runtime = this.shimRuntime;
    this.shimRuntime = null;
    this.shimInitPromise = null;
    if (runtime) {
      await new Promise<void>((resolve) => runtime.server.close(() => resolve()));
      await rm(runtime.binDir, { recursive: true, force: true }).catch(() => undefined);
    }
  }

  private async finalizeLogin(
    scope: ClientScope,
    state: ScopeSessionState,
    delta: Record<string, string>,
    loginPromptOutput: string,
  ): Promise<void> {
    // Atomic swap: replace envDelta in memory without touching running remote sessions.
    state.envDelta = delta;
    state.envVersion += 1;
    for (const key of Object.keys(delta)) {
      state.knownKeys.add(key);
    }
    state.expired = false;
    state.lastError = null;

    const statusOutput = await this.queryStatusText(delta);
    const combinedText = statusOutput || loginPromptOutput;
    const rawEpochSec = delta.GITLAB_LOGIN_EXPIRES
      ? Number.parseInt(delta.GITLAB_LOGIN_EXPIRES, 10)
      : Number.NaN;
    const expiresAt =
      Number.isFinite(rawEpochSec) && rawEpochSec > 1_000_000_000
        ? new Date(rawEpochSec * 1000).toISOString()
        : parseGitLabExpiryIso(combinedText, this.now());
    state.expiresAt = expiresAt;
    const inferredHost =
      normalizeGitLabUrl(state.gitlabUrl)?.host ??
      normalizeGitLabUrl(delta.GITLAB_URL ?? delta.GITLAB_HOST)?.host ??
      null;
    state.statusText = inferredHost
      ? `${inferredHost} · in-memory token only`
      : "In-memory token only";

    if (state.expiryTimer) clearTimeout(state.expiryTimer);
    const delayMs = Math.max(1_000, Date.parse(expiresAt) - this.now());
    state.expiryTimer = setTimeout(() => {
      state.expiryTimer = null;
      this.markExpired(scope, "GitLab session has expired.");
    }, delayMs);

    this.notifySessionChanged(scope);
    this.emitStatus(scope, true, state);
  }

  private queryStatusText(envDelta: Record<string, string>): Promise<string | null> {
    return new Promise((resolve) => {
      try {
        const child = this.spawnImpl(this.command, ["status"], {
          env: {
            ...process.env,
            ...envDelta,
          },
          stdio: ["ignore", "pipe", "pipe"],
        });
        let output = "";
        const timer = setTimeout(() => {
          try {
            child.kill("SIGTERM");
          } catch {
            // ignore
          }
          resolve(output.trim() || null);
        }, STATUS_TIMEOUT_MS);
        child.stdout?.on("data", (chunk: Buffer | string) => {
          output += typeof chunk === "string" ? chunk : chunk.toString("utf8");
        });
        child.stderr?.on("data", (chunk: Buffer | string) => {
          output += typeof chunk === "string" ? chunk : chunk.toString("utf8");
        });
        child.once("error", () => {
          clearTimeout(timer);
          resolve(null);
        });
        child.once("close", () => {
          clearTimeout(timer);
          resolve(output.trim() || null);
        });
      } catch {
        resolve(null);
      }
    });
  }

  private runRemoteLogout(envDelta: Record<string, string>): Promise<void> {
    return new Promise((resolve) => {
      try {
        const child = this.spawnImpl("sh", ["-c", LOGOUT_WRAPPER_SCRIPT], {
          env: {
            ...process.env,
            ...envDelta,
            SAINT_GITLAB_LOGIN_BIN: this.command,
          },
          stdio: "ignore",
        });
        const timer = setTimeout(() => {
          try {
            child.kill("SIGTERM");
          } catch {
            // ignore
          }
          resolve();
        }, LOGOUT_TIMEOUT_MS);
        child.once("error", () => {
          clearTimeout(timer);
          resolve();
        });
        child.once("close", () => {
          clearTimeout(timer);
          resolve();
        });
      } catch {
        resolve();
      }
    });
  }

  private clearSessionMemory(
    scope: ClientScope,
    state: ScopeSessionState,
    statusText: string | null,
  ): void {
    const hadSession = Object.keys(state.envDelta).length > 0;
    state.envDelta = {};
    if (hadSession) {
      state.envVersion += 1;
    }
    state.expired = false;
    state.expiresAt = null;
    state.statusText = statusText;
    if (state.expiryTimer) {
      clearTimeout(state.expiryTimer);
      state.expiryTimer = null;
    }
    if (state.disconnectTimer) {
      clearTimeout(state.disconnectTimer);
      state.disconnectTimer = null;
    }
    if (hadSession) {
      this.notifySessionChanged(scope);
    }
  }

  private notifySessionChanged(scope: ClientScope): void {
    for (const listener of this.onSessionChangedListeners) {
      try {
        listener(scope);
      } catch {
        // ignore listener errors
      }
    }
  }

  private getOrCreateScope(scope: ClientScope): ScopeSessionState {
    const key = scopeKey(scope);
    let state = this.scopes.get(key);
    if (!state) {
      state = {
        envDelta: {},
        knownKeys: new Set<string>(),
        envVersion: 0,
        expired: false,
        expiresAt: null,
        gitlabUrl: null,
        statusText: null,
        lastError: null,
        pending: null,
        expiryTimer: null,
        disconnectTimer: null,
        activeConnections: 0,
      };
      this.scopes.set(key, state);
    }
    return state;
  }

  private buildStatusSnapshot(available: boolean, state: ScopeSessionState): GitLabAuthStatus {
    const pendingFlow: GitLabAuthPendingFlow | null = state.pending
      ? {
          verificationUrl: state.pending.verificationUrl,
          userCode: state.pending.userCode,
          rawOutput: state.pending.rawOutput,
          startedAt: state.pending.startedAt,
        }
      : null;

    return {
      available,
      authenticated: Object.keys(state.envDelta).length > 0,
      expired: state.expired,
      expiresAt: state.expiresAt,
      gitlabUrl: state.gitlabUrl,
      statusText: state.statusText,
      pendingFlow,
      lastError: state.lastError,
    };
  }

  private emitStatus(
    scope: ClientScope,
    available: boolean,
    state: ScopeSessionState,
  ): GitLabAuthStatus {
    const snapshot = this.buildStatusSnapshot(available, state);
    this.emitter.emit(`status:${scopeKey(scope)}`, { status: snapshot } satisfies GitLabAuthEvent);
    return snapshot;
  }
}

function parseEnvDeltaJson(raw: string): Record<string, string> | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  try {
    const parsed = JSON.parse(trimmed) as Record<string, unknown>;
    const cleanDelta: Record<string, string> = {};
    for (const [key, value] of Object.entries(parsed)) {
      if (IGNORED_SHELL_ENV_KEYS.has(key)) continue;
      if (typeof value === "string") {
        cleanDelta[key] = value;
      }
    }
    return cleanDelta;
  } catch {
    return null;
  }
}

function extractLastNonEmptyLine(text: string): string | null {
  const lines = text
    .split(/\r?\n/u)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
  return lines.at(-1) ?? null;
}

export const defaultGitLabLoginSessionStore = new GitLabLoginSessionStore();

export function getActiveGitLabLoginEnv(scope: ClientScope): Readonly<Record<string, string>> {
  return defaultGitLabLoginSessionStore.getEnv(scope);
}

export function getSoleActiveGitLabLoginEnv(): Readonly<Record<string, string>> {
  return defaultGitLabLoginSessionStore.getSoleActiveEnv();
}

export function getActiveGitLabShimEnv(
  scope: ClientScope,
  existingPath: string | undefined,
): Record<string, string> {
  return defaultGitLabLoginSessionStore.getShimEnv(scope, existingPath);
}
