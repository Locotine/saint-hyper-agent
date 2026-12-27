#!/usr/bin/env bun
/**
 * Contract conformance for the native Rust `saint-server`.
 *
 * The web client decodes every RPC response with the schemas in `packages/contracts`.
 * The Rust server builds its responses by hand, so a field it leaves out or shapes
 * differently only shows up in the client, where a bad stream chunk used to take down
 * the whole connection. This script starts the real binary against an isolated home,
 * calls every read-only RPC, runs scripted mutation and subscription stream flows,
 * and decodes each reply and push frame with the client's own schemas.
 *
 * Usage: bun scripts/rust-contract-conformance.ts [--skip-build] [--bin path] [--json]
 * Add --compare-server path/to/apps/server/src/index.ts to replay against a trusted TypeScript checkout.
 * Add --dump file.json to also write both servers' normalized replies for review.
 * Windows comparisons can exercise computer input with SAINT_COMPUTER_BACKEND=fake.
 * Device cases on Windows only check responses for a missing simulator.
 * Comparison exits nonzero on any untested RPC, inconclusive case or observed difference.
 * The default mode exits 1 when a reply does not match its contract, or a call fails in a way
 * its case did not declare. Only simulators on macOS may fail, as they depend on Xcode.
 */

import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import { Database } from "bun:sqlite";
import crypto from "node:crypto";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";

import * as Contracts from "@saint/contracts";
import { Exit, Schema } from "effect";
import { Rpc, RpcSchema } from "effect/unstable/rpc";

import { FAKE_WINDOW_ID, startFakeDesktopHost } from "./lib/desktop-host.ts";
import { comparableExternalMcpExit } from "./lib/external-mcp-comparison.ts";
import { comparableFlowExit } from "./lib/flow-comparison.ts";
import { compareForge, installFakePrograms } from "./lib/forge-comparison.ts";
import { comparableRuntimeValues } from "./lib/runtime-comparison.ts";
import { comparableProjectOrder } from "./lib/snapshot-comparison.ts";

const ROOT = path.resolve(import.meta.dir, "..");
const args = process.argv.slice(2);
const SKIP_BUILD = args.includes("--skip-build");
const referenceIndex = args.indexOf("--compare-server");
const reference = referenceIndex < 0 ? undefined : path.resolve(args[referenceIndex + 1]!);
const AS_JSON = args.includes("--json");
const dumpIndex = args.indexOf("--dump");
/** With --compare-server, writes both servers' normalized replies here for review. */
const DUMP = dumpIndex < 0 ? undefined : path.resolve(args[dumpIndex + 1]!);
const binIndex = args.indexOf("--bin");
const BIN =
  binIndex >= 0
    ? path.resolve(args[binIndex + 1]!)
    : path.join(
        ROOT,
        "target",
        "debug",
        process.platform === "win32" ? "saint-server.exe" : "saint-server",
      );

/** Methods whose name says they only read, and so are safe to call in the read-only sweep. */
const READ_ONLY_METHOD = /\.(get|list|subscribe|status|read|search|describe)[A-Z.]?|\.status$/;
/** Read-only by name but slow, networked, or host-mutating in practice. */
const SKIPPED_METHODS = new Set<string>([]);
const UNARY_TIMEOUT_MS = 15_000;
const STREAM_WINDOW_MS = 1_500;
/** Streams that end by themselves, and the event that says they did their work. */
const FINITE_STREAMS: Readonly<Record<string, string>> = {
  "git.createDetachedWorktree": "completed",
  "git.runStackedAction": "action_finished",
  "projects.provisionFromGitHub": "completed",
};
/** What every simulator call must answer where there is no Xcode. */
const NO_SIMULATOR =
  process.platform === "darwin" ? undefined : /^UNSUPPORTED(?:_PLATFORM)?: .*requires macOS/;

type AnyRpc = Rpc.AnyWithProps;

type Outcome =
  | { readonly kind: "ok"; readonly detail?: string }
  | { readonly kind: "not-implemented"; readonly detail: string }
  | { readonly kind: "rpc-error"; readonly detail: string }
  | { readonly kind: "mismatch"; readonly detail: string }
  | { readonly kind: "timeout"; readonly detail: string };

interface CaseResult {
  readonly name: string;
  readonly method: string;
  readonly outcome: Outcome;
}

function collectRpcs(): Map<string, AnyRpc> {
  const rpcs = new Map<string, AnyRpc>();
  for (const value of Object.values(Contracts) as unknown[]) {
    if (
      (typeof value === "function" || (typeof value === "object" && value !== null)) &&
      "successSchema" in value &&
      "payloadSchema" in value &&
      typeof (value as { _tag?: unknown })._tag === "string"
    ) {
      const rpc = value as unknown as AnyRpc;
      rpcs.set(rpc._tag, rpc);
    }
  }
  return rpcs;
}

/** Contract schemas decode without services; the RPC client relies on the same. */
type ServiceFreeCodec = Schema.Codec<unknown, unknown, never, never>;

/** Decodes JSON wire values the way the web client's `RpcSerialization.layerJson` does. */
function jsonDecoder(schema: Schema.Top) {
  const decode = Schema.decodeUnknownExit(
    Schema.toCodecJson(schema) as unknown as ServiceFreeCodec,
  );
  return (input: unknown) => decode(input, { errors: "all" });
}

function acceptsPayload(rpc: AnyRpc, payload: unknown): boolean {
  return Exit.isSuccess(jsonDecoder(rpc.payloadSchema as Schema.Top)(payload));
}

interface SeedContext {
  readonly home: string;
  readonly cwd: string;
  readonly projectId: string;
  readonly groupProjectId: string;
  readonly threadId: string;
  readonly automationId: string;
  readonly flowId: string;
  readonly goalId: string;
  readonly taskId: string;
  readonly docLogicalPath: string;
  readonly visualId: string;
  readonly claudeHome: string;
  readonly marketplacePath: string;
  readonly pluginName: string;
}

/** Payloads to try in order; the first the method's payload schema accepts is sent. */
function candidatePayloads(seed: SeedContext): unknown[] {
  const {
    cwd,
    projectId,
    groupProjectId,
    threadId,
    automationId,
    flowId,
    taskId,
    docLogicalPath,
    visualId,
    claudeHome,
    marketplacePath,
    pluginName,
  } = seed;
  const now = new Date();
  const oneHourAgo = new Date(now.getTime() - 60 * 60 * 1000);
  return [
    {},
    { cwd },
    { projectId },
    { threadId },
    { threadId, projectId },
    { projectId, cwd },
    { cwd, relativePath: "README.md" },
    { cwd, path: "README.md" },
    { cwd, filePath: "README.md", rev: "HEAD" },
    { cwd, query: "readme" },
    { cwd, query: "readme", limit: 10 },
    { rootPath: cwd, query: "README", limit: 10 },
    { query: "readme" },
    { query: "readme", limit: 10 },
    { threadId, limit: 10 },
    { projectId, limit: 10 },
    { cwd, limit: 10 },
    { provider: "claudeAgent" },
    { provider: "claudeAgent", cwd },
    { provider: "claudeAgent", threadId },
    { provider: "claudeAgent", marketplacePath, pluginName, homePath: claudeHome },
    { instanceId: "claudeAgent" },
    { automationId },
    { flowId },
    { state: "open" },
    { providers: ["claudeAgent", "codex"] },
    { udid: "00000000-0000-0000-0000-000000000001" },
    { threadId, fromTurnCount: 0, toTurnCount: 0 },
    { threadId, toTurnCount: 0 },
    { threadId, visualId },
    { projectId: groupProjectId, taskId },
    { projectId: groupProjectId, logicalPath: docLogicalPath },
    { source: "events", threadId, limit: 10 },
    { utcOffsetMinutes: 0 },
    { provider: "claudeAgent", utcOffsetMinutes: 0 },
    { from: oneHourAgo.toISOString(), to: now.toISOString(), slotBoundaries: [] },
  ];
}

function describeCause(cause: unknown): string {
  const text = String(cause);
  return text.length > 4_000 ? `${text.slice(0, 4_000)}…` : text;
}

function decoders(rpc: AnyRpc) {
  const success = rpc.successSchema as Schema.Top;
  const stream = RpcSchema.isStreamSchema(success) ? success : undefined;
  return {
    isStream: stream !== undefined,
    chunk: stream ? jsonDecoder(Schema.NonEmptyArray(stream.success)) : undefined,
    exit: jsonDecoder(Rpc.exitSchema(rpc as never) as unknown as Schema.Top),
  };
}

function failureCode(exit: unknown): { code?: string; message?: string } {
  const cause = (exit as { cause?: ReadonlyArray<{ _tag?: string; error?: unknown }> }).cause;
  const error = cause?.find((reason) => reason._tag === "Fail")?.error as
    | { code?: unknown; message?: unknown }
    | undefined;
  return {
    ...(typeof error?.code === "string" ? { code: error.code } : {}),
    ...(typeof error?.message === "string" ? { message: error.message } : {}),
  };
}

interface StreamHandle {
  readonly payload: unknown;
  readonly items: unknown[];
  readonly chunks: unknown[][];
  readonly getExit: () => unknown | undefined;
  waitFor(predicate: (items: unknown[]) => boolean, timeoutMs?: number): Promise<boolean>;
  close(): void;
}

class RpcSocket {
  private nextId = 0;
  private readonly handlers = new Map<string, (frame: Record<string, unknown>) => void>();
  private constructor(private readonly socket: WebSocket) {
    // Match the web transport so long sweeps retain the same connection.
    const ping = setInterval(() => {
      if (socket.readyState === WebSocket.OPEN) socket.send(JSON.stringify({ _tag: "Ping" }));
    }, 5000);
    socket.addEventListener("close", () => clearInterval(ping), { once: true });
    socket.addEventListener("message", (event) => {
      const frames = JSON.parse(String(event.data)) as unknown;
      for (const frame of Array.isArray(frames) ? frames : [frames]) {
        const record = frame as Record<string, unknown>;
        const handler = this.handlers.get(String(record.requestId));
        handler?.(record);
      }
    });
  }

  static async open(url: string, origin: string): Promise<RpcSocket> {
    const socket = new WebSocket(url, { headers: { Origin: origin } } as never);
    await new Promise<void>((resolve, reject) => {
      socket.addEventListener("open", () => resolve(), { once: true });
      socket.addEventListener("error", () => reject(new Error(`WebSocket failed: ${url}`)), {
        once: true,
      });
    });
    return new RpcSocket(socket);
  }

  /** Sends one request; resolves with every chunk and the exit (if one arrived in time). */
  request(
    method: string,
    payload: unknown,
    waitMs: number,
    stream: boolean,
  ): Promise<{ chunks: unknown[][]; exit: unknown | undefined }> {
    if (this.socket.readyState !== WebSocket.OPEN)
      throw new Error("RPC socket disconnected before " + method);
    const id = String(this.nextId++);
    const chunks: unknown[][] = [];
    return new Promise((resolve) => {
      const finish = (exit: unknown | undefined) => {
        clearTimeout(timer);
        this.handlers.delete(id);
        if (exit === undefined && stream) {
          this.socket.send(JSON.stringify({ _tag: "Interrupt", requestId: id }));
        }
        resolve({ chunks, exit });
      };
      const timer = setTimeout(() => finish(undefined), waitMs);
      this.handlers.set(id, (frame) => {
        if (frame._tag === "Chunk") {
          chunks.push(frame.values as unknown[]);
          this.socket.send(JSON.stringify({ _tag: "Ack", requestId: id }));
        } else if (frame._tag === "Exit") {
          finish(frame.exit);
        }
      });
      this.socket.send(JSON.stringify({ _tag: "Request", id, tag: method, payload, headers: [] }));
    });
  }

  /** Keeps a stream subscription open while caller triggers mutations and inspects pushed items. */
  openStream(method: string, payload: unknown): StreamHandle {
    const id = String(this.nextId++);
    const chunks: unknown[][] = [];
    const items: unknown[] = [];
    let exitFrame: unknown | undefined;
    const waiters = new Set<() => void>();
    const notify = () => {
      for (const wake of waiters) wake();
    };
    this.handlers.set(id, (frame) => {
      if (frame._tag === "Chunk") {
        const vals = frame.values as unknown[];
        chunks.push(vals);
        items.push(...vals);
        this.socket.send(JSON.stringify({ _tag: "Ack", requestId: id }));
        notify();
      } else if (frame._tag === "Exit") {
        exitFrame = frame.exit;
        this.handlers.delete(id);
        notify();
      }
    });
    this.socket.send(JSON.stringify({ _tag: "Request", id, tag: method, payload, headers: [] }));
    return {
      payload,
      items,
      chunks,
      getExit: () => exitFrame,
      waitFor: (predicate, timeoutMs = 4_000) => {
        if (predicate(items)) return Promise.resolve(true);
        return new Promise((resolve) => {
          const onEvent = () => {
            if (predicate(items)) {
              clearTimeout(timer);
              waiters.delete(onEvent);
              resolve(true);
            }
          };
          const timer = setTimeout(() => {
            waiters.delete(onEvent);
            resolve(predicate(items));
          }, timeoutMs);
          waiters.add(onEvent);
        });
      },
      close: () => {
        if (this.handlers.delete(id)) {
          this.socket.send(JSON.stringify({ _tag: "Interrupt", requestId: id }));
        }
      },
    };
  }

  close(): void {
    this.socket.close();
  }
}

async function freePort(): Promise<number> {
  return await new Promise((resolve, reject) => {
    const server = net.createServer();
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() =>
        typeof address === "object" && address
          ? resolve(address.port)
          : reject(new Error("no port")),
      );
    });
  });
}

async function waitForHealth(base: string, child: ChildProcess): Promise<void> {
  const deadline = Date.now() + 30_000;
  while (Date.now() < deadline) {
    if (child.exitCode !== null) throw new Error(`saint-server exited with ${child.exitCode}`);
    try {
      if ((await fetch(`${base}/health`)).ok) return;
    } catch {}
    await new Promise((resolve) => setTimeout(resolve, 150));
  }
  throw new Error("saint-server did not become healthy");
}

/** A config shaped like a long-lived real one: legacy names, an invalid entry, a custom rule. */
const SEEDED_KEYBINDINGS = [
  { key: "mod+b", command: "sidebar.toggle", when: "!terminalFocus" },
  { key: "mod+k", command: "sidebar.search" },
  { key: "mod+e", command: "commandPalette.toggle" },
  { key: "mod+g", command: "chat.newGemini" },
  { key: "a+b", command: "diff.toggle" },
  { key: "mod+shift+9", command: "script.build-app.run" },
];

const MODEL_SELECTION = {
  provider: "claudeAgent",
  model: "claude-sonnet-5-5",
  options: { effort: "medium" },
} as const;

/** Seeds an isolated Claude plugin marketplace inside the temporary conformance home. */
function seedClaudeMarketplace(home: string): {
  claudeHome: string;
  marketplacePath: string;
  pluginName: string;
} {
  const claudeHome = path.join(home, "claude-home");
  const marketplacePath = path.join(claudeHome, "plugins", "marketplaces", "conformance-mkt");
  const pluginDir = path.join(marketplacePath, "plugins", "conformance-plugin");
  const skillDir = path.join(pluginDir, "skills", "demo");
  fs.mkdirSync(path.join(marketplacePath, ".claude-plugin"), { recursive: true });
  fs.mkdirSync(skillDir, { recursive: true });
  fs.writeFileSync(
    path.join(skillDir, "SKILL.md"),
    "---\nname: demo\ndescription: Conformance skill\n---\n# Demo\n",
  );
  fs.writeFileSync(
    path.join(marketplacePath, ".claude-plugin", "marketplace.json"),
    JSON.stringify(
      {
        name: "conformance-mkt",
        displayName: "Conformance Marketplace",
        plugins: [
          {
            name: "conformance-plugin",
            description: "Conformance plugin",
            source: "./plugins/conformance-plugin",
            category: "tools",
          },
        ],
      },
      null,
      2,
    ),
  );
  fs.writeFileSync(
    path.join(claudeHome, "plugins", "known_marketplaces.json"),
    JSON.stringify(
      {
        "conformance-mkt": {
          installLocation: marketplacePath,
          source: { source: "directory", path: marketplacePath },
        },
      },
      null,
      2,
    ),
  );
  fs.writeFileSync(
    path.join(claudeHome, "settings.json"),
    JSON.stringify({ enabledPlugins: { "conformance-plugin@conformance-mkt": true } }, null, 2),
  );
  return { claudeHome, marketplacePath, pluginName: "conformance-plugin" };
}

/** Seeds an inline visual file on disk for the seeded thread. */
function seedInlineVisual(home: string, threadId: string): string {
  const visualId = "vis_0123456789abcdef0123456789abcdef";
  const threadHash = crypto.createHash("sha256").update(threadId).digest("hex");
  const dir = path.join(home, "userdata", "attachments", "visuals", threadHash);
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(path.join(dir, `${visualId}.html`), "<h1>Conformance Visual</h1>");
  return visualId;
}

type CallFn = (
  name: string,
  method: string,
  payload: unknown,
  expect?: (value: unknown) => string | null,
  mustSucceed?: boolean,
) => Promise<{ result: CaseResult; value: unknown }>;

/** Creates a committed git repo, registers a project, group hub, thread, automation, flow, and hub fixtures. */
async function seedFixtures(
  home: string,
  callWithValue: CallFn,
  results: CaseResult[],
): Promise<SeedContext | null> {
  const cwd = path.join(home, "project");
  const groupCwd = path.join(home, "group-hub");
  fs.mkdirSync(cwd, { recursive: true });
  fs.mkdirSync(groupCwd, { recursive: true });
  fs.writeFileSync(path.join(cwd, "README.md"), "# conformance\n");
  const git = (...gitArgs: string[]) =>
    spawnSync("git", gitArgs, {
      cwd,
      env: {
        ...process.env,
        GIT_AUTHOR_NAME: "t",
        GIT_AUTHOR_EMAIL: "t@example.invalid",
        GIT_COMMITTER_NAME: "t",
        GIT_COMMITTER_EMAIL: "t@example.invalid",
        // Both servers then seed the same commit, so SHAs and dates compare directly.
        GIT_AUTHOR_DATE: "2026-01-01T00:00:00Z",
        GIT_COMMITTER_DATE: "2026-01-01T00:00:00Z",
      },
    });
  git("init", "-q", "-b", "main");
  git("add", "-A");
  git("commit", "-q", "-m", "init");

  const projectId = crypto.randomUUID();
  const groupProjectId = crypto.randomUUID();
  const threadId = crypto.randomUUID();
  const createdAt = new Date().toISOString();

  const dispatchSeed = async (command: Record<string, unknown> & { type: string }) => {
    const { result } = await callWithValue(
      `seed ${command.type}`,
      "orchestration.dispatchCommand",
      command,
      undefined,
      true,
    );
    results.push(result);
    return result.outcome.kind === "ok";
  };

  const projectOk = await dispatchSeed({
    type: "project.create",
    commandId: crypto.randomUUID(),
    projectId,
    title: "Conformance",
    workspaceRoot: cwd,
    createdAt,
  });
  const groupOk = await dispatchSeed({
    type: "project.create",
    commandId: crypto.randomUUID(),
    projectId: groupProjectId,
    title: "Conformance Hub",
    createWorkspaceRootIfMissing: true,
    workspaceRoot: groupCwd,
    kind: "group",
    createdAt,
  });
  const threadOk = await dispatchSeed({
    type: "thread.create",
    commandId: crypto.randomUUID(),
    threadId,
    projectId,
    title: "Conformance thread",
    modelSelection: MODEL_SELECTION,
    runtimeMode: "full-access",
    branch: null,
    worktreePath: null,
    createdAt,
  });
  // Every thread list must stay readable with a handed off thread in it.
  const handoffOk = await dispatchSeed({
    type: "thread.handoff.create",
    commandId: crypto.randomUUID(),
    threadId: `${threadId}-handoff`,
    sourceThreadId: threadId,
    projectId,
    title: "Conformance handoff",
    modelSelection: MODEL_SELECTION,
    runtimeMode: "full-access",
    interactionMode: "default",
    branch: null,
    worktreePath: null,
    importedMessages: [],
    createdAt,
  });
  if (!projectOk || !groupOk || !threadOk || !handoffOk) return null;

  const autoRes = await callWithValue(
    "seed automation.create",
    "automation.create",
    {
      projectId,
      name: "Conformance Auto",
      prompt: "Check repo status",
      schedule: { type: "manual" },
      modelSelection: MODEL_SELECTION,
    },
    undefined,
    true,
  );
  results.push(autoRes.result);
  const automationId =
    ((autoRes.value as { id?: string })?.id as string | undefined) ?? crypto.randomUUID();

  const flowRes = await callWithValue(
    "seed flow.start",
    "flow.start",
    {
      projectId,
      template: "bugfix",
      goal: "Conformance flow smoke check",
      modelSelection: MODEL_SELECTION,
      runtimeMode: "full-access",
    },
    undefined,
    true,
  );
  results.push(flowRes.result);
  const flowId =
    ((flowRes.value as { run?: { id?: string } })?.run?.id as string | undefined) ?? "flow_seed";

  // Exercise controls while the seed run is live, before unrelated RPCs and provider completion.
  for (const action of ["pause", "resume", "cancel"]) {
    const { result } = await callWithValue(
      "flow.action " + action,
      "flow.action",
      { flowId, action },
      undefined,
      true,
    );
    results.push(result);
  }

  const cfgRes = await callWithValue(
    "seed projectAgent.configure",
    "projectAgent.configure",
    {
      requestId: crypto.randomUUID(),
      projectId: groupProjectId,
      coordinatorName: "Conformance Coordinator",
      coordinatorModelSelection: MODEL_SELECTION,
    },
    undefined,
    true,
  );
  results.push(cfgRes.result);

  const goalRes = await callWithValue(
    "seed projectAgent.startGoal",
    "projectAgent.startGoal",
    {
      requestId: crypto.randomUUID(),
      projectId: groupProjectId,
      objective: "Verify conformance read-only and mutation RPCs",
    },
    undefined,
    true,
  );
  results.push(goalRes.result);
  const goalId = ((goalRes.value as { id?: string })?.id as string | undefined) ?? "goal_seed";

  const taskRes = await callWithValue(
    "seed projectAgent.createTask",
    "projectAgent.createTask",
    {
      requestId: crypto.randomUUID(),
      projectId: groupProjectId,
      goalId,
      title: "Seeded conformance task",
    },
    undefined,
    true,
  );
  results.push(taskRes.result);
  const taskId = ((taskRes.value as { id?: string })?.id as string | undefined) ?? "task_seed";

  const docLogicalPath = "conformance-notes.md";
  const docRes = await callWithValue(
    "seed projectAgent.writeDocument",
    "projectAgent.writeDocument",
    {
      requestId: crypto.randomUUID(),
      projectId: groupProjectId,
      logicalPath: docLogicalPath,
      content: "# Hub Notes\nSeeded for conformance.\n",
    },
    undefined,
    true,
  );
  results.push(docRes.result);

  const visualId = seedInlineVisual(home, threadId);
  const { claudeHome, marketplacePath, pluginName } = seedClaudeMarketplace(home);

  return {
    home,
    cwd,
    projectId,
    groupProjectId,
    threadId,
    automationId,
    flowId,
    goalId,
    taskId,
    docLogicalPath,
    visualId,
    claudeHome,
    marketplacePath,
    pluginName,
  };
}

function checkStreamChunks(
  name: string,
  method: string,
  rpc: AnyRpc,
  stream: StreamHandle,
  expect: (items: unknown[]) => string | null,
): CaseResult {
  const decode = decoders(rpc);
  for (const chunk of stream.chunks) {
    const decoded = decode.chunk!(chunk);
    if (Exit.isFailure(decoded)) {
      return {
        name,
        method,
        outcome: { kind: "mismatch", detail: describeCause(decoded.cause) },
      };
    }
  }
  const exitFrame = stream.getExit();
  if (exitFrame !== undefined) {
    const decoded = decode.exit(exitFrame);
    if (Exit.isFailure(decoded)) {
      return {
        name,
        method,
        outcome: { kind: "mismatch", detail: describeCause(decoded.cause) },
      };
    }
  }
  const problem = expect(stream.items);
  return problem
    ? { name, method, outcome: { kind: "mismatch", detail: problem } }
    : { name, method, outcome: { kind: "ok", detail: `${stream.items.length} event(s)` } };
}

// Compare the same named scenarios, never persist provider output, paths or request bodies.
type Sample = {
  name: string;
  method: string;
  input: string;
  output: string;
  kind: string;
  value?: unknown;
};
function fingerprint(home: string, value: unknown): string {
  return crypto
    .createHash("sha256")
    .update(JSON.stringify(normalize(home, value)))
    .digest("hex");
}

// Commits, signatures and import keys hash the temporary home and the time of the run.
const HASHED_FIELDS = new Set(["hash", "prevHash", "sig", "sha", "key", "projectKey", "threadKey"]);
const DIGEST = /^(?:[\da-f]{40}|[\da-f]{64}|[\w+/]{86}==)$/;

function normalize(home: string, value: unknown): unknown {
  const canonical = (v: unknown): unknown => {
    if (Array.isArray(v)) return v.map(canonical);
    if (v && typeof v === "object")
      return Object.fromEntries(
        Object.entries(v)
          .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
          .map(([k, item]) => [
            k,
            HASHED_FIELDS.has(k) && typeof item === "string" && DIGEST.test(item)
              ? "<digest>"
              : canonical(item),
          ]),
      );
    if (typeof v !== "string") return v;
    return (
      v
        .replaceAll(home, "<home>")
        .replaceAll(home.replaceAll("\\", "/"), "<home>")
        .replace(/(?<=\b|mcp_int_)[\da-f]{8}-(?:[\da-f]{4}-){3}[\da-f]{12}\b/gi, "<uuid>")
        .replace(
          /\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})/g,
          "<timestamp>",
        )
        // Flow node threads are named from a random run ID on both servers.
        .replace(/\bflow-[\da-f]{32}\b/g, "flow-<id>")
    );
  };
  return canonical(value);
}

/** Puts a security finding and a stuck message in the running server's database. */
function seedStuckWork(home: string, projectId: string, threadId: string): number {
  const db = new Database(path.join(home, "userdata", "state.sqlite"));
  try {
    db.exec("PRAGMA busy_timeout = 5000");
    const now = new Date().toISOString();
    const consumer = "provider-command-reactor.v1";
    db.query(
      `INSERT INTO cyber_security_assessments (assessment_id, project_id, verdict, threshold,
         inventory_json, categories_json, started_at, finished_at, ingested)
       VALUES ('conformance-scan', ?1, 'fail', 'high', '{}', '[]', ?2, ?2, 1)`,
    ).run(projectId, now);
    db.query(
      `INSERT INTO cyber_security_findings (finding_id, project_id, assessment_id, title, severity,
         category, file, line, detail, fix, created_at, updated_at)
       VALUES ('conformance-finding', ?1, 'conformance-scan', 'Token in source', 'high',
         'secrets', 'README.md', 1, 'A token is committed.', 'Remove it.', ?2, ?2)`,
    ).run(projectId, now);
    db.query(
      `INSERT OR IGNORE INTO orchestration_consumer_state
         (consumer_name, last_acked_sequence, created_at, updated_at) VALUES (?1, 0, ?2, ?2)`,
    ).run(consumer, now);
    const { sequence } = db
      .query("SELECT MIN(sequence) AS sequence FROM orchestration_events WHERE stream_id = ?1")
      .get(threadId) as { sequence: number };
    db.query(
      `INSERT OR REPLACE INTO orchestration_event_deliveries (consumer_name, event_sequence,
         thread_id, state, attempt_count, last_error, updated_at)
       VALUES (?1, ?2, ?3, 'dead', 3, 'The provider never answered.', ?4)`,
    ).run(consumer, sequence, threadId, now);
    return sequence;
  } finally {
    db.close();
  }
}

/** A checkout one commit behind its remote, with a change of its own to commit. */
function seedPullFixture(home: string): string {
  const remote = path.join(home, "pull-remote");
  const cwd = path.join(home, "pull-work");
  const git = (where: string, ...gitArgs: string[]) => {
    const done = spawnSync("git", gitArgs, { cwd: where, encoding: "utf8" });
    if (done.status !== 0) throw new Error(`git ${gitArgs.join(" ")}: ${done.stderr}`);
  };
  const identify = (where: string) => {
    git(where, "config", "user.name", "t");
    git(where, "config", "user.email", "t@example.invalid");
    git(where, "config", "commit.gpgsign", "false");
  };
  fs.mkdirSync(remote);
  git(remote, "init", "-q", "-b", "main");
  identify(remote);
  fs.writeFileSync(path.join(remote, "a.txt"), "one\n");
  git(remote, "add", "-A");
  git(remote, "commit", "-q", "-m", "one");
  git(home, "clone", "-q", remote, cwd);
  identify(cwd);
  fs.writeFileSync(path.join(remote, "pulled.txt"), "two\n");
  git(remote, "add", "-A");
  git(remote, "commit", "-q", "-m", "two");
  return cwd;
}

async function run(samples: Sample[], entry?: string, terminalOnly = false): Promise<CaseResult[]> {
  if (!entry && !SKIP_BUILD && !terminalOnly) {
    const build = spawnSync("cargo", ["build", "-p", "saint-server"], {
      cwd: ROOT,
      stdio: "inherit",
    });
    if (build.status !== 0) throw new Error("cargo build -p saint-server failed");
  }
  if (!fs.existsSync(BIN)) throw new Error(`saint-server binary not found at ${BIN}`);

  const root = fs.mkdtempSync(path.join(os.tmpdir(), "saint-contract-"));
  // Keep identity inputs identical while isolating each server's filesystem.
  const home = path.join(root, "fixture");
  fs.mkdirSync(path.join(home, "userdata"), { recursive: true });
  fs.writeFileSync(
    path.join(home, "userdata", "keybindings.json"),
    `${JSON.stringify(SEEDED_KEYBINDINGS, null, 2)}\n`,
  );
  const port = await freePort();
  const base = `http://127.0.0.1:${port}`;
  const env: NodeJS.ProcessEnv = { ...process.env, RUST_LOG: "warn" };
  delete env.SAINT_AUTH_TOKEN;
  delete env.SAINT_RUST_DB_PATH;
  delete env.SAINT_RUST_UPSTREAM_URL;
  env.SAINT_DESKTOP_PARENT_STDIN = "1";
  delete env.SAINT_IDLE_EXIT_MS;
  delete env.SAINT_CLIENT_SCOPED;
  delete env.SAINT_PUBLIC_URL;
  Object.assign(env, {
    HOME: home,
    USERPROFILE: home,
    CODEX_HOME: path.join(home, "codex"),
    CLAUDE_CONFIG_DIR: path.join(home, "claude"),
    GEMINI_CONFIG_DIR: path.join(home, ".gemini"),
    XDG_CONFIG_HOME: path.join(home, ".config"),
    XDG_DATA_HOME: path.join(home, ".local", "share"),
    // Claude itself runs, without a login and without a way to reach its API.
    ANTHROPIC_BASE_URL: "http://127.0.0.1:9",
    // A temporary HOME alone does not isolate the Linux desktop keyring.
    ...(process.platform === "linux" ? { DBUS_SESSION_BUS_ADDRESS: "unix:path=/dev/null" } : {}),
  });
  for (const key of Object.keys(env))
    if (/(?:TOKEN|PASSWORD|API_KEY|SECRET|HOST_SOCKET|HOST_CAPABILITY)$/i.test(key))
      delete env[key];
  const desktop = await startFakeDesktopHost(root);
  Object.assign(env, desktop.env);
  // Fakes shadow the real `gh`, so no case can reach GitHub.
  const fakes = installFakePrograms(home);
  if (fakes) env.PATH = `${fakes}${path.delimiter}${env.PATH ?? ""}`;
  // The login shell's PATH would put the real programs first again.
  env.SAINT_PATH_HYDRATED = "1";
  env.SAINT_SHELL_ENV_HYDRATED = "1";
  const child = spawn(
    entry ? process.execPath : BIN,
    [
      ...(entry ? [entry] : []),
      "--host",
      "127.0.0.1",
      "--port",
      String(port),
      "--home-dir",
      home,
      "--no-browser",
    ],
    {
      cwd: home,
      env,
      stdio: ["pipe", "ignore", "pipe"],
    },
  );
  let stderr = "";
  child.stderr?.on("data", (chunk) => {
    stderr += String(chunk);
  });

  const results: CaseResult[] = [];
  try {
    await waitForHealth(base, child);
    const negotiation = (await (
      await fetch(
        `${base}/ws/negotiate?x-saint-client-build=conformance&x-saint-protocol-epoch=1&x-saint-protocol-min-revision=3&x-saint-protocol-max-revision=3`,
      )
    ).json()) as { serverInstanceId: string; negotiatedRevision: number };
    const socket = await RpcSocket.open(
      `ws://127.0.0.1:${port}/ws?x-saint-client-build=conformance&x-saint-protocol-epoch=1&x-saint-protocol-revision=${negotiation.negotiatedRevision}&x-saint-server-instance=${negotiation.serverInstanceId}`,
      base,
    );
    const rpcs = collectRpcs();

    const validateStreamChunks = (...args: Parameters<typeof checkStreamChunks>): CaseResult => {
      const [name, method, , stream] = args;
      const result = checkStreamChunks(...args);
      if (reference) {
        const output = comparableRuntimeValues(
          comparableProjectOrder({ exit: stream.getExit(), items: stream.items }),
        );
        samples.push({
          name,
          method,
          input: fingerprint(home, stream.payload),
          output: fingerprint(home, output),
          kind:
            result.outcome.kind !== "ok" ? "invalid" : stream.items.length ? "events" : "silent",
          ...(DUMP
            ? { value: { input: normalize(home, stream.payload), output: normalize(home, output) } }
            : {}),
        });
      }
      return result;
    };

    const callWithValue: CallFn = async (name, method, payload, expect, mustSucceed = false) => {
      const rpc = rpcs.get(method);
      if (!rpc) {
        return {
          result: { name, method, outcome: { kind: "mismatch", detail: "no contract" } },
          value: undefined,
        };
      }
      const decode = decoders(rpc);
      const finishedBy = FINITE_STREAMS[method];
      const connection =
        method === "bootstrap.negotiate"
          ? await RpcSocket.open(`ws://127.0.0.1:${port}/ws/bootstrap`, base)
          : socket;
      const { chunks, exit } = await connection
        .request(
          method,
          payload,
          decode.isStream && !finishedBy ? STREAM_WINDOW_MS : UNARY_TIMEOUT_MS,
          decode.isStream,
        )
        .finally(() => {
          if (connection !== socket) connection.close();
        });
      if (reference) {
        const reply = exit as { _tag?: string; value?: { redirectUrl?: string } } | undefined;
        // Only the exact callback for this run's ephemeral listener is equivalent.
        const comparedExit =
          method === "server.getMcpConnectorSetup" &&
          reply?.value?.redirectUrl === base + "/oauth/mcp/callback"
            ? { ...reply, value: { ...reply.value, redirectUrl: "<listener>/oauth/mcp/callback" } }
            : exit;
        const launcher = entry ? [process.execPath, entry] : [BIN];
        const output = comparableRuntimeValues(
          comparableProjectOrder({
            exit: comparableExternalMcpExit(
              method,
              comparableFlowExit(method, comparedExit),
              launcher,
            ),
            items: chunks.flat(),
          }),
        );
        samples.push({
          name,
          method,
          input: fingerprint(home, payload),
          output: fingerprint(home, output),
          kind:
            reply?._tag ??
            (decode.isStream ? (chunks.flat().length ? "events" : "silent") : "timeout"),
          ...(DUMP
            ? {
                value: {
                  input: normalize(home, payload),
                  output: normalize(home, output),
                },
              }
            : {}),
        });
      }
      for (const chunk of chunks) {
        const decoded = decode.chunk!(chunk);
        if (Exit.isFailure(decoded)) {
          return {
            result: {
              name,
              method,
              outcome: { kind: "mismatch", detail: describeCause(decoded.cause) },
            },
            value: undefined,
          };
        }
      }
      if (exit === undefined) {
        return {
          result:
            decode.isStream && !finishedBy
              ? { name, method, outcome: { kind: "ok", detail: `${chunks.length} chunk(s)` } }
              : {
                  name,
                  method,
                  outcome: { kind: "timeout", detail: `no reply in ${UNARY_TIMEOUT_MS}ms` },
                },
          value: undefined,
        };
      }
      const decoded = decode.exit(exit);
      if (Exit.isFailure(decoded)) {
        return {
          result: {
            name,
            method,
            outcome: { kind: "mismatch", detail: describeCause(decoded.cause) },
          },
          value: undefined,
        };
      }
      const value = decoded.value as Exit.Exit<unknown, unknown>;
      if (Exit.isFailure(value)) {
        const { code, message } = failureCode(exit);
        const detail = `${code ?? "error"}: ${message ?? ""}`.trim();
        if (mustSucceed) {
          return {
            result: { name, method, outcome: { kind: "mismatch", detail } },
            value: undefined,
          };
        }
        return {
          result: {
            name,
            method,
            outcome:
              code === "METHOD_NOT_FOUND"
                ? { kind: "not-implemented", detail }
                : { kind: "rpc-error", detail },
          },
          value: undefined,
        };
      }
      const rawValue = (exit as { value?: unknown }).value;
      if (
        finishedBy &&
        !chunks.flat().some((item) => (item as { kind?: string }).kind === finishedBy)
      ) {
        return {
          result: {
            name,
            method,
            outcome: { kind: "mismatch", detail: `no ${finishedBy} event` },
          },
          value: undefined,
        };
      }
      const problem = expect?.(rawValue);
      return {
        result: problem
          ? { name, method, outcome: { kind: "mismatch", detail: problem } }
          : { name, method, outcome: { kind: "ok" } },
        value: rawValue,
      };
    };

    const call = async (
      name: string,
      method: string,
      payload: unknown,
      expect?: (value: unknown) => string | null,
      // True, or the failure that is the right answer: its code, or a pattern of "code: message".
      mustSucceed: boolean | string | RegExp = false,
    ): Promise<CaseResult> => {
      const { result } = await callWithValue(name, method, payload, expect, mustSucceed === true);
      if (typeof mustSucceed === "boolean") return result;
      const { outcome } = result;
      const isExpected = (detail: string) =>
        typeof mustSucceed === "string"
          ? detail.startsWith(mustSucceed + ":")
          : mustSucceed.test(detail);
      if (outcome.kind === "rpc-error" && isExpected(outcome.detail))
        return { name, method, outcome: { kind: "ok" } };
      return {
        name,
        method,
        outcome: {
          kind: "mismatch",
          detail: "Expected " + String(mustSucceed) + ", got " + JSON.stringify(outcome),
        },
      };
    };

    // Keep PTY teardown independent of dev-server process teardown on Windows.
    if (terminalOnly) {
      const seed = { threadId: crypto.randomUUID(), cwd: home };
      const termStream = socket.openStream("terminal.subscribeEvents", {});
      results.push(
        await call(
          "terminal.open",
          "terminal.open",
          { threadId: seed.threadId, terminalId: "conf-term", cwd: seed.cwd, cols: 80, rows: 24 },
          undefined,
          true,
        ),
        await call(
          "terminal.write",
          "terminal.write",
          { threadId: seed.threadId, terminalId: "conf-term", data: "echo ok\n" },
          undefined,
          true,
        ),
        await call(
          "terminal.ackOutput",
          "terminal.ackOutput",
          { threadId: seed.threadId, terminalId: "conf-term", bytes: 128 },
          undefined,
          true,
        ),
        await call(
          "terminal.resize",
          "terminal.resize",
          { threadId: seed.threadId, terminalId: "conf-term", cols: 100, rows: 30 },
          undefined,
          true,
        ),
        await call(
          "terminal.clear",
          "terminal.clear",
          { threadId: seed.threadId, terminalId: "conf-term" },
          undefined,
          true,
        ),
        await call(
          "terminal.restart",
          "terminal.restart",
          { threadId: seed.threadId, terminalId: "conf-term", cwd: seed.cwd, cols: 100, rows: 30 },
          (value) =>
            (value as { status: string }).status === "running" ? null : "terminal not running",
          true,
        ),
        await call(
          "terminal.close",
          "terminal.close",
          { threadId: seed.threadId, terminalId: "conf-term" },
          undefined,
          true,
        ),
      );
      await termStream.waitFor((items) =>
        items.some((e) => (e as { type?: string }).type === "cleared"),
      );
      termStream.close();
      results.push(
        validateStreamChunks(
          "terminal.subscribeEvents emits valid PTY events",
          "terminal.subscribeEvents",
          rpcs.get("terminal.subscribeEvents")!,
          termStream,
          (items) =>
            items.some((e) => (e as { type?: string }).type === "cleared")
              ? null
              : "missing cleared terminal event",
        ),
      );
      socket.close();
      return results;
    }
    const seed = await seedFixtures(home, callWithValue, results);
    results.push(
      await call(
        "flow.templates",
        "flow.templates",
        {},
        (value) =>
          (value as { templates?: unknown[] }).templates?.length === 5
            ? null
            : "expected five built-in templates",
        true,
      ),
    );

    const methods = [...rpcs.keys()].toSorted();
    const unreached: string[] = [];
    for (const method of methods) {
      const rpc = rpcs.get(method)!;
      if (!READ_ONLY_METHOD.test(method) || SKIPPED_METHODS.has(method)) continue;
      const payload = seed
        ? candidatePayloads(seed)
            .map((candidate) =>
              method.startsWith("projectAgent.") &&
              candidate &&
              typeof candidate === "object" &&
              "projectId" in candidate
                ? { ...candidate, projectId: seed.groupProjectId }
                : candidate,
            )
            .find((candidate) => acceptsPayload(rpc, candidate))
        : acceptsPayload(rpc, {})
          ? {}
          : undefined;
      if (payload === undefined) {
        unreached.push(method);
        continue;
      }
      const expected = method === "device.list" || method === "device.describeUi";
      const result = await call(
        method,
        method,
        payload,
        undefined,
        expected ? NO_SIMULATOR : undefined,
      );
      // Its models and commands come from the Claude CLI itself, where this machine has one.
      const noClaude =
        method.startsWith("provider.") &&
        result.outcome.kind === "rpc-error" &&
        result.outcome.detail.includes("Claude CLI is not installed") &&
        Bun.which("claude", { PATH: env.PATH ?? "" }) === null;
      results.push(noClaude ? { name: method, method, outcome: { kind: "ok" } } : result);
    }
    if (!reference && !AS_JSON && unreached.length > 0) {
      console.log(
        `Read-only methods without a synthesizable payload (${unreached.length}): ${unreached.join(", ")}\n`,
      );
    }

    // ── Scripted flows: keybindings + unknown thread checks ──────────
    const unknownThread = crypto.randomUUID();
    results.push(
      await call(
        "thread detail for an unknown thread is null",
        "orchestration.getThreadDetailSnapshot",
        { threadId: unknownThread },
        (value) => (value === null ? null : "expected null"),
        true,
      ),
      await call(
        "transcript for an unknown thread",
        "orchestration.getThreadTranscript",
        { threadId: unknownThread },
        undefined,
        true,
      ),
      await call(
        "list saved MCP connectors in an isolated home",
        "server.listMcpConnectors",
        {},
        (value) =>
          Array.isArray(value) && value.length === 0 ? null : "expected no saved connectors",
        true,
      ),
      await call(
        "disconnect missing MCP connector",
        "server.disconnectMcpConnector",
        { connectorId: "missing-connector" },
        (value) =>
          (value as { disconnected?: boolean }).disconnected === false
            ? null
            : "unexpected disconnect",
        true,
      ),
      await call(
        "reject insecure MCP connector URL",
        "server.connectMcpConnector",
        { url: "http://example.invalid/mcp" },
        undefined,
        /must start with https:/,
      ),
      await call(
        "MCP app callback uses the listening port",
        "server.getMcpConnectorSetup",
        {},
        (value) =>
          (value as { redirectUrl?: string }).redirectUrl === base + "/oauth/mcp/callback"
            ? null
            : "wrong MCP redirect",
        true,
      ),
      await call(
        "seeded keybindings resolve with issues",
        "server.getConfig",
        {},
        (value) => {
          const config = value as { issues?: unknown[]; keybindings?: { command: string }[] };
          if (config.issues?.length !== 1) return `expected 1 issue, got ${config.issues?.length}`;
          if (!config.keybindings?.some((rule) => rule.command === "chat.new")) {
            return "shipped defaults were not merged";
          }
          return null;
        },
        true,
      ),
      await call(
        "upsert a keybinding",
        "server.upsertKeybinding",
        { rule: { key: "mod+shift+y", command: "terminal.toggle" } },
        undefined,
        true,
      ),
      await call(
        "edit keybindings",
        "server.editKeybindings",
        { edits: [{ type: "reset", command: "terminal.toggle" }] },
        undefined,
        true,
      ),
      await call(
        "stale keybinding edit is a typed error",
        "server.editKeybindings",
        {
          edits: [{ type: "remove", rule: { key: "mod+alt+shift+0", command: "terminal.toggle" } }],
        },
        undefined,
        "KEYBINDINGS_EDIT_STALE",
      ),
    );

    if (seed) {
      // ── Live push & stream payload checks (Scope C.5) ──────────────
      const configStream = socket.openStream("server.subscribeConfig", {});
      const settingsStream = socket.openStream("server.subscribeSettings", {});
      const keepAwakeStream = socket.openStream("server.subscribeKeepAwake", {});
      await configStream.waitFor((items) =>
        items.some((e) => (e as { type?: string }).type === "snapshot"),
      );
      await settingsStream.waitFor((items) => items.length >= 1);
      await keepAwakeStream.waitFor((items) => items.length >= 1);

      results.push(
        await call(
          "server.updateSettings triggers settingsUpdated & keepAwake push",
          "server.updateSettings",
          { keepAwakeMode: "agent" },
          undefined,
          true,
        ),
        await call(
          "server.upsertKeybinding triggers configUpdated push",
          "server.upsertKeybinding",
          { rule: { key: "mod+shift+u", command: "terminal.toggle" } },
          undefined,
          true,
        ),
      );
      await configStream.waitFor(
        (items) =>
          items.some((e) => (e as { type?: string }).type === "settingsUpdated") &&
          items.some((e) => (e as { type?: string }).type === "configUpdated"),
      );
      await settingsStream.waitFor((items) => items.length >= 2);
      await keepAwakeStream.waitFor((items) => items.length >= 2);
      configStream.close();
      settingsStream.close();
      keepAwakeStream.close();

      results.push(
        validateStreamChunks(
          "server.subscribeConfig emits valid snapshot, settingsUpdated, configUpdated",
          "server.subscribeConfig",
          rpcs.get("server.subscribeConfig")!,
          configStream,
          (items) => {
            const types = items.map((e) => (e as { type?: string }).type);
            if (!types.includes("snapshot")) return "missing snapshot event";
            if (!types.includes("settingsUpdated")) return "missing settingsUpdated event";
            if (!types.includes("configUpdated")) return "missing configUpdated event";
            return null;
          },
        ),
        validateStreamChunks(
          "server.subscribeSettings emits valid initial + updated settings",
          "server.subscribeSettings",
          rpcs.get("server.subscribeSettings")!,
          settingsStream,
          (items) => (items.length >= 2 ? null : `expected >= 2 events, got ${items.length}`),
        ),
        validateStreamChunks(
          "server.subscribeKeepAwake emits valid initial + updated keepAwake",
          "server.subscribeKeepAwake",
          rpcs.get("server.subscribeKeepAwake")!,
          keepAwakeStream,
          (items) => {
            const modes = items.map(
              (item) => (item as { keepAwake: { mode: string } }).keepAwake.mode,
            );
            return modes[0] === "off" && modes.includes("agent")
              ? null
              : "missing off → agent transition";
          },
        ),
      );

      // Todo stream + CRUD
      const todoStream = socket.openStream("todo.subscribe", {});
      await todoStream.waitFor((items) =>
        items.some((e) => (e as { type?: string }).type === "snapshot"),
      );
      const todoCreate = await callWithValue(
        "todo.create",
        "todo.create",
        { id: crypto.randomUUID(), title: "Conformance todo", projectId: seed.projectId },
        undefined,
        true,
      );
      results.push(todoCreate.result);
      const todoId = (todoCreate.value as { id?: string })?.id;
      if (todoId) {
        results.push(
          await call(
            "todo.update",
            "todo.update",
            { id: todoId, completed: true },
            (value) =>
              (value as { completedAt?: unknown }).completedAt ? null : "todo was not completed",
            true,
          ),
          await call("todo.delete", "todo.delete", { id: todoId }, undefined, true),
        );
      }
      await todoStream.waitFor(
        (items) =>
          items.some((e) => (e as { type?: string }).type === "todo-upserted") &&
          items.some((e) => (e as { type?: string }).type === "todo-deleted"),
      );
      todoStream.close();
      results.push(
        validateStreamChunks(
          "todo.subscribe emits valid snapshot, todo-upserted, todo-deleted",
          "todo.subscribe",
          rpcs.get("todo.subscribe")!,
          todoStream,
          (items) => {
            const types = items.map((e) => (e as { type?: string }).type);
            if (!types.includes("snapshot")) return "missing snapshot";
            if (!types.includes("todo-upserted")) return "missing todo-upserted";
            if (!types.includes("todo-deleted")) return "missing todo-deleted";
            return null;
          },
        ),
      );

      // ── Scope A: terminal.ackOutput + real PTY flow + terminal.subscribeEvents ──
      // Verify local mutations against the filesystem and Git, independently of the reply.
      const { cwd, projectId } = seed;
      const local = async (method: string, payload: unknown, verify?: () => boolean) => {
        const rpc = rpcs.get(method);
        if (!rpc || !acceptsPayload(rpc, payload)) throw new Error("Invalid scenario: " + method);
        results.push(
          await call(
            method,
            method,
            payload,
            verify ? () => (verify() ? null : "local postcondition failed") : undefined,
            true,
          ),
        );
      };
      const gitOutput = (...args: string[]) =>
        spawnSync("git", args, { cwd, encoding: "utf8" }).stdout?.trim();
      await local("filesystem.browse", { cwd, partialPath: cwd });
      await local("projects.discoverScripts", { cwd, depth: 0 });
      await local("projects.prewarmSearchIndex", { cwd });
      await local("projects.resolveWorkspaceFileReferences", { cwd, relativePaths: ["README.md"] });
      const file = "compare.html";
      const contents = "<p>workspace check</p>\n";
      const absolute = path.join(cwd, file);
      await local("projects.createEntry", { cwd, relativePath: file, kind: "file" }, () =>
        fs.existsSync(absolute),
      );
      await local(
        "projects.writeFile",
        { cwd, relativePath: file, contents },
        () => fs.existsSync(absolute) && fs.readFileSync(absolute, "utf8") === contents,
      );
      await local("projects.createHtmlPreviewGrant", { path: absolute });
      await local("projects.createLocalFilePreviewGrant", { path: absolute });
      await local(
        "git.stageFiles",
        { cwd, paths: [file] },
        () => gitOutput("diff", "--cached", "--name-only") === file,
      );
      await local("git.workingTreeDiffStats", { cwd, scope: "staged" });
      await local(
        "git.unstageFiles",
        { cwd, paths: [file] },
        () => gitOutput("diff", "--cached", "--name-only") === "",
      );
      const renamed = path.join(cwd, "renamed.html");
      await local(
        "projects.renameEntry",
        { cwd, relativePath: file, newName: "renamed.html" },
        () => !fs.existsSync(absolute) && fs.existsSync(renamed),
      );
      const nested = path.join(cwd, "nested", "renamed.html");
      fs.mkdirSync(path.dirname(nested), { recursive: true });
      await local(
        "projects.moveEntry",
        { cwd, relativePath: "renamed.html", destinationDirectory: "nested" },
        () =>
          !fs.existsSync(renamed) &&
          fs.existsSync(nested) &&
          fs.readFileSync(nested, "utf8") === contents,
      );
      await local(
        "projects.deleteEntry",
        { cwd, relativePath: "nested/renamed.html" },
        () => !fs.existsSync(nested),
      );
      await local("git.blameLine", { cwd, filePath: "README.md", line: 1 });
      fs.appendFileSync(path.join(cwd, "README.md"), "stash fixture\n");
      if (
        spawnSync(
          "git",
          [
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=test@example.invalid",
            "stash",
            "push",
            "-m",
            "conformance",
            "--",
            "README.md",
          ],
          { cwd },
        ).status !== 0
      )
        throw new Error("Failed to create isolated stash");
      await local("git.stashInfo", { cwd });
      await local(
        "git.stashDrop",
        { cwd, stashRef: "stash@{0}" },
        () => gitOutput("stash", "list") === "",
      );
      const watchedDir = "workspace-watch";
      const watchRoot = path.join(cwd, watchedDir);
      fs.mkdirSync(watchRoot);
      const workspaceStream = socket.openStream("projects.subscribeWorkspaceChange", {
        cwd,
        directories: [watchedDir],
        watchGit: false,
      });
      const sawChange = (items: unknown[]) =>
        items.some((item) => {
          const event = item as { type?: string; directories?: string[] };
          return event.type === "changed" && event.directories?.includes(watchedDir);
        });
      try {
        // Keep writing until the watcher has subscribed, without assuming a startup delay.
        for (let i = 0; i < 10; i++) {
          fs.writeFileSync(path.join(watchRoot, "probe.txt"), "x".repeat(i + 1));
          if (await workspaceStream.waitFor(sawChange, 500)) break;
        }
        results.push(
          validateStreamChunks(
            "workspace watch reports the modified directory",
            "projects.subscribeWorkspaceChange",
            rpcs.get("projects.subscribeWorkspaceChange")!,
            workspaceStream,
            (items) => (sawChange(items) ? null : "missing workspace change"),
          ),
        );
      } finally {
        workspaceStream.close();
        fs.rmSync(watchRoot, { recursive: true, force: true });
      }
      const fileWatch = socket.openStream("projects.subscribeFileChange", {
        cwd,
        relativePath: "README.md",
      });
      const seen = await fileWatch.waitFor((items) => items.length > 0);
      fileWatch.close();
      results.push(
        validateStreamChunks(
          "file watch emits initial state",
          "projects.subscribeFileChange",
          rpcs.get("projects.subscribeFileChange")!,
          fileWatch,
          (items) =>
            seen && (items[0] as { type?: string })?.type === "changed"
              ? null
              : "missing initial changed event",
        ),
      );
      await local(
        "git.createBranch",
        { cwd, branch: "compare-local" },
        () => !!gitOutput("branch", "--list", "compare-local"),
      );
      fs.appendFileSync(path.join(cwd, "README.md"), "stash fixture\n");
      await local(
        "git.stashAndCheckout",
        { cwd, branch: "compare-local" },
        () =>
          gitOutput("branch", "--show-current") === "compare-local" &&
          gitOutput("stash", "list") === "" &&
          fs.readFileSync(path.join(cwd, "README.md"), "utf8").includes("stash fixture"),
      );
      const restored = await call("stash restored after checkout failure", "git.stashAndCheckout", {
        cwd,
        branch: "missing-branch",
      });
      if (
        restored.outcome.kind === "rpc-error" &&
        gitOutput("stash", "list") === "" &&
        gitOutput("branch", "--show-current") === "compare-local" &&
        fs.readFileSync(path.join(cwd, "README.md"), "utf8").includes("stash fixture")
      ) {
        results.push({ ...restored, outcome: { kind: "ok" } });
      } else {
        results.push({
          ...restored,
          outcome: { kind: "mismatch", detail: "Expected failed checkout with restored changes" },
        });
      }
      fs.writeFileSync(
        path.join(cwd, "README.md"),
        fs.readFileSync(path.join(cwd, "README.md"), "utf8").replace(/stash fixture\r?\n$/, ""),
      );
      await local(
        "git.checkout",
        { cwd, branch: "main" },
        () => gitOutput("branch", "--show-current") === "main",
      );
      const tree = path.join(home, "worktree");
      await local("git.createWorktree", { cwd, branch: "compare-local", path: tree }, () =>
        fs.existsSync(path.join(tree, "README.md")),
      );
      await local("git.removeWorktree", { cwd, path: tree }, () => !fs.existsSync(tree));
      const detached = path.join(home, "detached");
      await local(
        "git.createDetachedWorktree",
        { cwd, ref: "HEAD", path: detached },
        () =>
          fs.existsSync(path.join(detached, "README.md")) &&
          gitOutput("-C", detached, "rev-parse", "--abbrev-ref", "HEAD") === "HEAD",
      );
      if (fs.existsSync(detached)) {
        results.push(
          await call(
            "remove detached worktree",
            "git.removeWorktree",
            { cwd, path: detached },
            () => (fs.existsSync(detached) ? "worktree still exists" : null),
            true,
          ),
        );
      }
      const fresh = path.join(home, "fresh-repository");
      fs.mkdirSync(fresh);
      await local("git.init", { cwd: fresh }, () => fs.existsSync(path.join(fresh, ".git")));
      const lock = path.join(fresh, ".git", "index.lock");
      fs.writeFileSync(lock, "", { flag: "wx" });
      await local("git.removeIndexLock", { cwd: fresh }, () => !fs.existsSync(lock));
      gitOutput("-C", fresh, "remote", "add", "upstream", "https://github.com/fixture/example.git");
      const pinProject = crypto.randomUUID();
      results.push(
        await call(
          "create local pin project",
          "orchestration.dispatchCommand",
          {
            type: "project.create",
            commandId: crypto.randomUUID(),
            projectId: pinProject,
            title: "Local pins",
            workspaceRoot: fresh,
            createdAt: new Date().toISOString(),
          },
          undefined,
          true,
        ),
      );
      const foreign = await call("reject pin outside project", "pullRequests.setPinned", {
        projectId: pinProject,
        repository: "fixture/foreign",
        number: 1,
        isPinned: true,
      });
      results.push(
        foreign.outcome.kind === "rpc-error" && foreign.outcome.detail.includes("does not belong")
          ? { ...foreign, outcome: { kind: "ok" } }
          : {
              ...foreign,
              outcome: { kind: "mismatch", detail: "foreign repository pin was not rejected" },
            },
      );
      for (const isPinned of [true, false]) {
        if (!isPinned) gitOutput("-C", fresh, "remote", "remove", "upstream");
        results.push(
          await call(
            isPinned ? "pin local pull request" : "unpin local pull request",
            "pullRequests.setPinned",
            { projectId: pinProject, repository: "fixture/example", number: 1, isPinned },
            (value) =>
              (value as { isPinned: boolean }).isPinned === isPinned ? null : "pin mismatch",
            true,
          ),
        );
      }
      await local("orchestration.prepareQuitResume", {
        threadIds: [unknownThread],
        continuationPrompt: "Continue",
      });
      await local("flow.saveSpec", {
        projectId,
        yaml: "version: flow-v1\nname: check\nnodes:\n  - id: review\n    role: Reviewer\n    prompt: Check the sample\nedges: []\n",
      });
      await local("flow.specs", { projectId });

      // ── Scope A: automation.* + automation.subscribe ───────────────
      const autoStream = socket.openStream("automation.subscribe", {});
      await autoStream.waitFor((items) =>
        items.some((e) => (e as { type?: string }).type === "snapshot"),
      );
      results.push(
        await call(
          "automation.update",
          "automation.update",
          { id: seed.automationId, name: "Conformance Auto Updated" },
          undefined,
          true,
        ),
      );
      const runNowRes = await callWithValue(
        "automation.runNow",
        "automation.runNow",
        { automationId: seed.automationId },
        undefined,
        true,
      );
      results.push(runNowRes.result);
      const runId = (runNowRes.value as { run?: { id?: string } })?.run?.id;
      if (runId) {
        results.push(
          await call(
            "automation.markRunRead",
            "automation.markRunRead",
            { runId, unread: false },
            undefined,
            true,
          ),
          await call(
            "automation.archiveRun",
            "automation.archiveRun",
            { runId, archived: true },
            undefined,
            true,
          ),
          await call("automation.cancelRun", "automation.cancelRun", { runId }, undefined, true),
        );
      }
      const proposedAuto = await callWithValue(
        "automation.create pending proposal",
        "automation.create",
        {
          projectId: seed.projectId,
          name: "Proposed Auto",
          prompt: "Summarize PRs",
          schedule: { type: "manual" },
          modelSelection: MODEL_SELECTION,
          proposalState: "pending",
          enabled: false,
        },
        undefined,
        true,
      );
      results.push(proposedAuto.result);
      const proposedId = (proposedAuto.value as { id?: string })?.id;
      if (proposedId) {
        results.push(
          await call(
            "automation.resolveProposal",
            "automation.resolveProposal",
            { automationId: proposedId, resolution: "accepted" },
            (value) => {
              const def = (value as { definition?: { proposalState?: string; enabled?: boolean } })
                ?.definition;
              if (def?.proposalState !== "accepted") {
                return `expected proposalState=accepted, got ${def?.proposalState}`;
              }
              if (def?.enabled !== true) return "expected enabled=true after acceptance";
              return null;
            },
            true,
          ),
          await call("automation.delete", "automation.delete", { id: proposedId }, undefined, true),
        );
      }
      await autoStream.waitFor(
        (items) =>
          items.some((e) => (e as { type?: string }).type === "definition-upserted") &&
          items.some((e) => (e as { type?: string }).type === "run-upserted") &&
          items.some((e) => (e as { type?: string }).type === "definition-deleted"),
      );
      autoStream.close();
      results.push(
        validateStreamChunks(
          "automation.subscribe emits valid snapshot, definition-upserted, run-upserted, definition-deleted",
          "automation.subscribe",
          rpcs.get("automation.subscribe")!,
          autoStream,
          (items) => {
            const types = items.map((e) => (e as { type?: string }).type);
            if (!types.includes("snapshot")) return "missing snapshot";
            if (!types.includes("definition-upserted")) return "missing definition-upserted";
            if (!types.includes("run-upserted")) return "missing run-upserted";
            if (!types.includes("definition-deleted")) return "missing definition-deleted";
            return null;
          },
        ),
      );

      // ── Scope A: ledger.export, ledger.handle, ledger.verify + flow.killAll ──
      results.push(
        await call(
          "ledger.verify",
          "ledger.verify",
          {},
          (value) =>
            (value as { intact?: boolean })?.intact === true ? null : "expected intact=true",
          true,
        ),
        await call(
          "ledger.export",
          "ledger.export",
          {},
          (value) =>
            typeof (value as { jsonl?: unknown })?.jsonl === "string" &&
            (value as { jsonl: string }).jsonl.length > 0
              ? null
              : "expected non-empty jsonl export",
          true,
        ),
        await call(
          "ledger.handle missing returns null handle",
          "ledger.handle",
          { handle: "h:000000000000" },
          (value) =>
            (value as { handle?: unknown })?.handle === null ? null : "expected handle=null",
          true,
        ),
        await call("flow.killAll", "flow.killAll", {}, undefined, true),
      );

      // ── Scope A: orchestration.settleTurnDispatch + regenerateThreadTitle ──
      results.push(
        await call(
          "orchestration.settleTurnDispatch rejects unrecorded command without spawning",
          "orchestration.settleTurnDispatch",
          {
            command: {
              type: "thread.turn.start",
              commandId: crypto.randomUUID(),
              threadId: seed.threadId,
              message: {
                messageId: crypto.randomUUID(),
                role: "user",
                text: "probe",
                attachments: [],
              },
              runtimeMode: "full-access",
              interactionMode: "default",
              createdAt: new Date().toISOString(),
            },
          },
          (value) =>
            (value as { status?: string })?.status === "rejected"
              ? null
              : `expected rejected, got ${JSON.stringify(value)}`,
          true,
        ),
        await call(
          "orchestration.regenerateThreadTitle returns no-context on empty thread",
          "orchestration.regenerateThreadTitle",
          { threadId: seed.threadId },
          (value) =>
            (value as { status?: string })?.status === "no-context"
              ? null
              : `expected no-context, got ${JSON.stringify(value)}`,
          true,
        ),
        await call(
          "orchestration.replayEvents returns event array",
          "orchestration.replayEvents",
          { fromSequenceExclusive: 0, limit: 10 },
          (value) => (Array.isArray(value) ? null : "expected array"),
          true,
        ),
        await call(
          "orchestration.getInlineVisual reads seeded HTML",
          "orchestration.getInlineVisual",
          { threadId: seed.threadId, visualId: seed.visualId },
          (value) =>
            (value as { html?: string })?.html?.includes("Conformance Visual")
              ? null
              : "missing seeded visual HTML",
          true,
        ),
      );

      // Orchestration domain events live stream
      const domainStream = socket.openStream("orchestration.subscribeDomainEvents", {});
      results.push(
        await call(
          "orchestration.dispatchCommand thread.meta.update",
          "orchestration.dispatchCommand",
          {
            type: "thread.meta.update",
            commandId: crypto.randomUUID(),
            threadId: seed.threadId,
            title: "Conformance thread updated",
          },
          undefined,
          true,
        ),
      );
      await domainStream.waitFor((items) =>
        items.some((e) => (e as { type?: string }).type === "thread.meta-updated"),
      );
      domainStream.close();
      results.push(
        validateStreamChunks(
          "orchestration.subscribeDomainEvents emits valid thread.meta-updated",
          "orchestration.subscribeDomainEvents",
          rpcs.get("orchestration.subscribeDomainEvents")!,
          domainStream,
          (items) =>
            items.some((e) => (e as { type?: string }).type === "thread.meta-updated")
              ? null
              : "missing thread.meta-updated event",
        ),
      );

      // ── Scope A: gitLabAuth.* + gitLabAuth.subscribeEvents ─────────
      const gitlabStream = socket.openStream("gitLabAuth.subscribeEvents", {});
      results.push(
        await call(
          "gitLabAuth.startLogin invalid URL returns status with error",
          "gitLabAuth.startLogin",
          { gitlabUrl: "ftp://invalid.example" },
          (value) =>
            typeof (value as { lastError?: unknown })?.lastError === "string"
              ? null
              : "expected lastError on invalid URL",
          true,
        ),
        await call("gitLabAuth.cancelLogin", "gitLabAuth.cancelLogin", {}, undefined, true),
        await call("gitLabAuth.logout", "gitLabAuth.logout", {}, undefined, true),
      );
      await gitlabStream.waitFor((items) => items.length >= 1);
      gitlabStream.close();
      results.push(
        validateStreamChunks(
          "gitLabAuth.subscribeEvents emits valid GitLabAuthEvent",
          "gitLabAuth.subscribeEvents",
          rpcs.get("gitLabAuth.subscribeEvents")!,
          gitlabStream,
          (items) => (items.length >= 1 ? null : "expected at least 1 event"),
        ),
      );

      // ── Scope A: provider.listPlugins, provider.readPlugin ─────────
      results.push(
        await call(
          "provider.listPlugins discovers seeded Claude marketplace",
          "provider.listPlugins",
          { provider: "claudeAgent", cwd: seed.cwd, homePath: seed.claudeHome },
          (value) => {
            const marketplaces = (value as { marketplaces?: { name?: string }[] })?.marketplaces;
            return marketplaces?.some((m) => m.name === "conformance-mkt")
              ? null
              : `seeded marketplace missing: ${JSON.stringify(value)}`;
          },
          true,
        ),
        await call(
          "provider.readPlugin reads seeded plugin skills",
          "provider.readPlugin",
          {
            provider: "claudeAgent",
            marketplacePath: seed.marketplacePath,
            pluginName: seed.pluginName,
            homePath: seed.claudeHome,
          },
          (value) => {
            const skills = (value as { plugin?: { skills?: { name?: string }[] } })?.plugin?.skills;
            return skills?.some((s) => s.name === "demo")
              ? null
              : `expected demo skill, got ${JSON.stringify(value)}`;
          },
          true,
        ),
      );

      // ── Scope A: External MCP lifecycle ────────────────────────────
      const mcpCreate = await callWithValue(
        "server.createExternalMcpIntegration",
        "server.createExternalMcpIntegration",
        {
          name: "Conformance Client",
          projectScope: "selected",
          projectIds: [seed.projectId],
          capabilities: ["projects:read", "tasks:read"],
          clientKind: "claudeCode",
        },
        undefined,
        true,
      );
      results.push(mcpCreate.result);
      const integrationId = (mcpCreate.value as { integration?: { integrationId?: string } })
        ?.integration?.integrationId;
      const firstCode = (mcpCreate.value as { pairingCode?: string })?.pairingCode;
      if (integrationId) {
        results.push(
          await call(
            "server.listExternalMcpIntegrations includes created integration",
            "server.listExternalMcpIntegrations",
            {},
            (value) => {
              const items = value as { integrationId?: string }[];
              return Array.isArray(items) && items.some((i) => i.integrationId === integrationId)
                ? null
                : "created integration not listed";
            },
            true,
          ),
          await call(
            "server.refreshExternalMcpPairing rotates pairingCode",
            "server.refreshExternalMcpPairing",
            { integrationId },
            (value) => {
              const nextCode = (value as { pairingCode?: string })?.pairingCode;
              return nextCode && nextCode !== firstCode ? null : "pairingCode was not rotated";
            },
            true,
          ),
          await call(
            "server.revokeExternalMcpIntegration sets revoked=true",
            "server.revokeExternalMcpIntegration",
            { integrationId },
            (value) =>
              (value as { revoked?: boolean })?.revoked === true ? null : "expected revoked=true",
            true,
          ),
        );
      }

      // ── Scope A + B: projectAgent.* & projectAgent.library.* ───────
      const paStream = socket.openStream("projectAgent.subscribe", {
        projectId: seed.groupProjectId,
      });
      await paStream.waitFor((items) =>
        items.some((e) => (e as { type?: string }).type === "snapshot"),
      );

      results.push(
        await call(
          "projectAgent.linkProject",
          "projectAgent.linkProject",
          {
            requestId: crypto.randomUUID(),
            projectId: seed.groupProjectId,
            linkedProjectId: seed.projectId,
          },
          undefined,
          true,
        ),
        await call(
          "projectAgent.unlinkProject",
          "projectAgent.unlinkProject",
          {
            requestId: crypto.randomUUID(),
            projectId: seed.groupProjectId,
            linkedProjectId: seed.projectId,
          },
          undefined,
          true,
        ),
        await call(
          "projectAgent.linkProject re-link",
          "projectAgent.linkProject",
          {
            requestId: crypto.randomUUID(),
            projectId: seed.groupProjectId,
            linkedProjectId: seed.projectId,
          },
          undefined,
          true,
        ),
        await call(
          "projectAgent.listTasks returns seeded task",
          "projectAgent.listTasks",
          { projectId: seed.groupProjectId },
          (value) => {
            const tasks = (value as { tasks?: { id?: string }[] })?.tasks;
            return tasks?.some((t) => t.id === seed.taskId) ? null : "seeded task missing";
          },
          true,
        ),
        await call(
          "projectAgent.updateTask",
          "projectAgent.updateTask",
          {
            requestId: crypto.randomUUID(),
            projectId: seed.groupProjectId,
            taskId: seed.taskId,
            expectedRevision: 1,
            title: "Updated conformance task",
          },
          undefined,
          true,
        ),
        await call(
          "projectAgent.listDocuments returns seeded conformance-notes.md",
          "projectAgent.listDocuments",
          { projectId: seed.groupProjectId },
          (value) => {
            const docs = (value as { documents?: { logicalPath?: string }[] })?.documents;
            return docs?.some((d) => d.logicalPath === seed.docLogicalPath)
              ? null
              : "seeded document missing";
          },
          true,
        ),
        await call(
          "projectAgent.writeDocument revision 2",
          "projectAgent.writeDocument",
          {
            requestId: crypto.randomUUID(),
            projectId: seed.groupProjectId,
            logicalPath: seed.docLogicalPath,
            expectedRevision: 1,
            content: "# Hub Notes\nUpdated revision 2.\n",
          },
          undefined,
          true,
        ),
        await call(
          "projectAgent.readDocument returns revision 2",
          "projectAgent.readDocument",
          { projectId: seed.groupProjectId, logicalPath: seed.docLogicalPath },
          (value) =>
            (value as { document?: { revision?: number } })?.document?.revision === 2
              ? null
              : "expected revision 2",
          true,
        ),
        await call(
          "projectAgent.exportDocuments",
          "projectAgent.exportDocuments",
          {
            requestId: crypto.randomUUID(),
            projectId: seed.groupProjectId,
            logicalPaths: [seed.docLogicalPath],
            destinationDirectory: path.join(seed.home, "exported-docs"),
          },
          (value) =>
            ((value as { exportedPaths?: string[] })?.exportedPaths?.length ?? 0) === 1
              ? null
              : "expected 1 exported path",
          true,
        ),
        await call(
          "projectAgent.listActivity returns activity entries",
          "projectAgent.listActivity",
          { projectId: seed.groupProjectId },
          (value) =>
            ((value as { activity?: unknown[] })?.activity?.length ?? 0) > 0
              ? null
              : "expected non-empty activity",
          true,
        ),
        await call(
          "projectAgent.listEvidence",
          "projectAgent.listEvidence",
          { projectId: seed.groupProjectId, taskId: seed.taskId },
          undefined,
          true,
        ),
        await call(
          "projectAgent.listThreadIndex",
          "projectAgent.listThreadIndex",
          { projectId: seed.groupProjectId },
          undefined,
          true,
        ),
        await call(
          "projectAgent.excludeThread",
          "projectAgent.excludeThread",
          {
            requestId: crypto.randomUUID(),
            projectId: seed.groupProjectId,
            threadId: seed.threadId,
            excluded: true,
          },
          undefined,
          true,
        ),
        await call(
          "projectAgent.backfillSummaries",
          "projectAgent.backfillSummaries",
          { requestId: crypto.randomUUID(), projectId: seed.groupProjectId },
          undefined,
          true,
        ),
        await call(
          "projectAgent.refreshDigest",
          "projectAgent.refreshDigest",
          { requestId: crypto.randomUUID(), projectId: seed.groupProjectId },
          undefined,
          true,
        ),
        await call(
          "projectAgent.pause",
          "projectAgent.pause",
          { requestId: crypto.randomUUID(), projectId: seed.groupProjectId },
          undefined,
          true,
        ),
        await call(
          "projectAgent.resume",
          "projectAgent.resume",
          { requestId: crypto.randomUUID(), projectId: seed.groupProjectId },
          undefined,
          true,
        ),
        await call(
          "projectAgent.archive",
          "projectAgent.archive",
          { requestId: crypto.randomUUID(), projectId: seed.groupProjectId },
          undefined,
          true,
        ),
        await call(
          "projectAgent.unarchive",
          "projectAgent.unarchive",
          { requestId: crypto.randomUUID(), projectId: seed.groupProjectId },
          undefined,
          true,
        ),
        await call(
          "projectAgent.restartCoordinator",
          "projectAgent.restartCoordinator",
          { requestId: crypto.randomUUID(), projectId: seed.groupProjectId },
          undefined,
          true,
        ),
        await call(
          "projectAgent.resolveWorker",
          "projectAgent.resolveWorker",
          {
            requestId: crypto.randomUUID(),
            projectId: seed.groupProjectId,
            threadId: seed.threadId,
            action: "stop",
          },
          undefined,
          "NOT_FOUND",
        ),
      );

      // Goal control lifecycle on the seeded goal, then start a second goal after stopping it
      results.push(
        await call(
          "projectAgent.updateGoal",
          "projectAgent.updateGoal",
          {
            requestId: crypto.randomUUID(),
            projectId: seed.groupProjectId,
            goalId: seed.goalId,
            expectedRevision: 1,
            objective: "Lifecycle goal v2",
          },
          undefined,
          true,
        ),
        await call(
          "projectAgent.pauseGoal",
          "projectAgent.pauseGoal",
          {
            requestId: crypto.randomUUID(),
            projectId: seed.groupProjectId,
            goalId: seed.goalId,
            expectedRevision: 2,
          },
          undefined,
          true,
        ),
        await call(
          "projectAgent.resumeGoal",
          "projectAgent.resumeGoal",
          {
            requestId: crypto.randomUUID(),
            projectId: seed.groupProjectId,
            goalId: seed.goalId,
            expectedRevision: 3,
          },
          undefined,
          true,
        ),
        await call(
          "projectAgent.stopGoal",
          "projectAgent.stopGoal",
          {
            requestId: crypto.randomUUID(),
            projectId: seed.groupProjectId,
            goalId: seed.goalId,
            expectedRevision: 4,
          },
          undefined,
          true,
        ),
        await call(
          "projectAgent.startGoal after stopping previous goal",
          "projectAgent.startGoal",
          {
            requestId: crypto.randomUUID(),
            projectId: seed.groupProjectId,
            objective: "Follow-up goal",
          },
          undefined,
          true,
        ),
      );

      // Wait for the last write, not an earlier activity already in the buffer.
      const completedGoalSequence = await paStream.waitFor((items) =>
        items.some((item) => {
          const event = item as { type?: string; activity?: { kind?: string } };
          return event.type === "activity-appended" && event.activity?.kind === "goal-started";
        }),
      );
      paStream.close();
      results.push(
        validateStreamChunks(
          "projectAgent.subscribe emits valid snapshot, document-head-updated, activity-appended",
          "projectAgent.subscribe",
          rpcs.get("projectAgent.subscribe")!,
          paStream,
          (items) => {
            const types = items.map((e) => (e as { type?: string }).type);
            if (!types.includes("snapshot")) return "missing snapshot";
            if (!types.includes("document-head-updated")) return "missing document-head-updated";
            if (!completedGoalSequence) return "missing follow-up goal activity";
            const revisions = items.flatMap((item) => {
              const event = item as { type?: string; goal?: { revision?: number } };
              return event.type === "goal-upserted" ? [event.goal?.revision] : [];
            });
            if (revisions.join(",") !== "2,3,4,5,1") return "unexpected goal revision sequence";
            return null;
          },
        ),
      );

      // Git-versioned Library lifecycle (Scope B top priority)
      const libListRes = await callWithValue(
        "projectAgent.library.list",
        "projectAgent.library.list",
        { projectId: seed.groupProjectId },
        undefined,
        true,
      );
      results.push(libListRes.result);
      const libRoot = (libListRes.value as { root?: string })?.root;
      const libMkdirRes = await callWithValue(
        "projectAgent.library.mkdir",
        "projectAgent.library.mkdir",
        { projectId: seed.groupProjectId, relativePath: "Specs" },
        undefined,
        true,
      );
      results.push(libMkdirRes.result);
      if (libRoot) {
        fs.writeFileSync(path.join(libRoot, "Specs", "brief.md"), "# Conformance Brief\n");
      }
      results.push(
        await call(
          "projectAgent.library.mkdir rename parent",
          "projectAgent.library.mkdir",
          { projectId: seed.groupProjectId, relativePath: "Design" },
          undefined,
          true,
        ),
      );
      const libRenameRes = await callWithValue(
        "projectAgent.library.rename",
        "projectAgent.library.rename",
        { projectId: seed.groupProjectId, from: "Specs", to: "Design/Specs" },
        undefined,
        true,
      );
      results.push(libRenameRes.result);
      const renameSha = (libRenameRes.value as { commitSha?: string })?.commitSha;
      results.push(
        await call(
          "projectAgent.library.history",
          "projectAgent.library.history",
          { projectId: seed.groupProjectId },
          (value) =>
            ((value as { commits?: unknown[] })?.commits?.length ?? 0) >= 2
              ? null
              : "expected >= 2 git commits in library history",
          true,
        ),
        await call(
          "projectAgent.library.delete",
          "projectAgent.library.delete",
          { projectId: seed.groupProjectId, relativePath: "Design/Specs/brief.md" },
          undefined,
          true,
        ),
      );
      if (renameSha && /^[0-9a-f]{40}$/.test(renameSha)) {
        results.push(
          await call(
            "projectAgent.library.restore",
            "projectAgent.library.restore",
            {
              projectId: seed.groupProjectId,
              relativePath: "Design/Specs/brief.md",
              sha: renameSha,
            },
            undefined,
            true,
          ),
        );
      }
      results.push(
        await call(
          "projectAgent.library.status",
          "projectAgent.library.status",
          { projectId: seed.groupProjectId },
          undefined,
          true,
        ),
      );

      // Delete a throwaway hub group
      const disposableGroupId = crypto.randomUUID();
      const disposableCwd = path.join(seed.home, "disposable-hub");
      fs.mkdirSync(disposableCwd, { recursive: true });
      results.push(
        await call(
          "seed disposable group for projectAgent.delete",
          "orchestration.dispatchCommand",
          {
            type: "project.create",
            commandId: crypto.randomUUID(),
            projectId: disposableGroupId,
            title: "Disposable Hub",
            workspaceRoot: disposableCwd,
            createWorkspaceRootIfMissing: true,
            kind: "group",
            createdAt: new Date().toISOString(),
          },
          undefined,
          true,
        ),
        await call(
          "projectAgent.delete",
          "projectAgent.delete",
          {
            requestId: crypto.randomUUID(),
            projectId: disposableGroupId,
            confirmName: "Disposable Hub",
          },
          (value) =>
            (value as { deletedProjectId?: string })?.deletedProjectId === disposableGroupId
              ? null
              : "deletedProjectId mismatch",
          true,
        ),
      );

      await compareForge({
        home,
        call: async (name, method, payload, verify, mustSucceed) =>
          results.push(await call(name, method, payload, verify, mustSucceed)),
      });

      // ── Scope B: pullRequests.setAutoFix (enabled: false & true) ───
      results.push(
        await call(
          "pullRequests.setAutoFix disable returns null state",
          "pullRequests.setAutoFix",
          {
            threadId: seed.threadId,
            pullRequestUrl: "https://github.com/octocat/hello-world/pull/1",
            enabled: false,
          },
          (value) =>
            (value as { state?: unknown })?.state === null ? null : "expected state=null",
          true,
        ),
        await call(
          "pullRequests.setAutoFix enable rejects invalid URL with domain error (not METHOD_NOT_FOUND)",
          "pullRequests.setAutoFix",
          {
            threadId: seed.threadId,
            pullRequestUrl: "not-a-github-pr-url",
            enabled: true,
          },
          undefined,
          "INVALID_INPUT",
        ),
      );

      // ── Scope B: computer.getThreadState + device.getThreadState ───
      results.push(
        await call(
          "computer.getThreadState returns typed snapshot",
          "computer.getThreadState",
          { threadId: seed.threadId },
          undefined,
          true,
        ),
        await call(
          "device.getThreadState returns typed snapshot",
          "device.getThreadState",
          { threadId: seed.threadId },
          undefined,
          true,
        ),
      );

      // ── UI Sync stream + presence push ─────────────────────────────
      const uiStream = socket.openStream("uiSync.subscribe", {});
      await uiStream.waitFor((items) =>
        items.some((e) => (e as { type?: string }).type === "snapshot"),
      );
      results.push(
        await call(
          "uiSync.updatePresence",
          "uiSync.updatePresence",
          {
            clientId: "conformance-client",
            deviceLabel: "Conformance",
            deviceType: "desktop",
            isPwa: false,
            activeThreadId: seed.threadId,
            activeRoute: "/",
            typingInThreadId: null,
          },
          undefined,
          true,
        ),
      );
      await uiStream.waitFor((items) =>
        items.some((e) => (e as { type?: string }).type === "presenceUpdated"),
      );
      uiStream.close();
      results.push(
        validateStreamChunks(
          "uiSync.subscribe emits valid snapshot + presenceUpdated",
          "uiSync.subscribe",
          rpcs.get("uiSync.subscribe")!,
          uiStream,
          (items) => {
            const types = items.map((e) => (e as { type?: string }).type);
            if (!types.includes("snapshot")) return "missing snapshot";
            if (!types.includes("presenceUpdated")) return "missing presenceUpdated";
            return null;
          },
        ),
      );

      const workspace = path.join(home, "import-project");
      const sessions = path.join(
        home,
        "claude",
        "projects",
        workspace.replace(/[^a-zA-Z0-9]/g, "-"),
      );
      fs.mkdirSync(workspace, { recursive: true });
      fs.mkdirSync(sessions, { recursive: true });
      const sessionId = crypto.randomUUID();
      const source = path.join(sessions, sessionId + ".jsonl");
      const parentUuid = crypto.randomUUID();
      const original =
        JSON.stringify({
          type: "user",
          sessionId,
          uuid: parentUuid,
          parentUuid: null,
          timestamp: new Date().toISOString(),
          cwd: workspace,
          message: { role: "user", content: "Import fixture" },
        }) +
        "\n" +
        JSON.stringify({
          type: "assistant",
          sessionId,
          parentUuid,
          uuid: crypto.randomUUID(),
          timestamp: new Date().toISOString(),
          cwd: workspace,
          message: {
            role: "assistant",
            content: [{ type: "text", text: "Reply" }],
            stop_reason: "end_turn",
          },
        }) +
        "\n";
      fs.writeFileSync(source, original);
      const catalog = await callWithValue(
        "discover seeded Claude conversation",
        "orchestration.listProjectImports",
        { providers: ["claudeAgent"] },
        undefined,
        true,
      );
      results.push(catalog.result);
      const projects = (
        catalog.value as
          | {
              projects: Array<{
                key: string;
                workspaceRoot: string;
                threads: Array<{ key: string }>;
              }>;
            }
          | undefined
      )?.projects;
      const project = projects?.find((p) => path.resolve(p.workspaceRoot) === workspace);
      const threadKey = project?.threads[0]?.key;
      if (!project || !threadKey) {
        results.push({
          name: "import fixture",
          method: "orchestration.listProjectImports",
          outcome: { kind: "mismatch", detail: "missing seeded Claude conversation" },
        });
      } else {
        const request = { projectKey: project.key, threadKey };
        const imported = await callWithValue(
          "import Claude conversation",
          "orchestration.importProject",
          request,
          (value) =>
            (value as { status: string }).status === "imported" ? null : "expected imported",
          true,
        );
        results.push(imported.result);
        const threadId = (imported.value as { threadId?: string } | undefined)?.threadId;
        if (threadId) {
          results.push(
            await call(
              "repeat Claude import",
              "orchestration.importProject",
              request,
              (value) =>
                (value as { threadId: string }).threadId === threadId &&
                fs.readFileSync(source, "utf8") === original
                  ? null
                  : "duplicate thread or modified source",
              true,
            ),
          );
          results.push(
            await call(
              "read imported history",
              "orchestration.loadProjectImportHistory",
              { threadId },
              undefined,
              true,
            ),
          );
          const target = crypto.randomUUID();
          results.push(
            await call(
              "create direct import target",
              "orchestration.dispatchCommand",
              {
                type: "thread.create",
                commandId: crypto.randomUUID(),
                threadId: target,
                projectId: (imported.value as { projectId: string }).projectId,
                title: "Direct import",
                modelSelection: MODEL_SELECTION,
                runtimeMode: "approval-required",
                branch: null,
                worktreePath: null,
                createdAt: new Date().toISOString(),
              },
              undefined,
              true,
            ),
          );
          results.push(
            await call(
              "import Claude session by ID",
              "orchestration.importThread",
              { threadId: target, externalId: sessionId },
              (value) =>
                (value as { threadId: string }).threadId === target ? null : "wrong target",
              true,
            ),
          );
        }
      }
      for (const [method, reason, payload] of [
        [
          "provider.compactThread",
          /no persisted provider binding exists/,
          { threadId: unknownThread },
        ],
        [
          "server.prewarmVoice",
          /Voice transcription is unavailable for provider/,
          { provider: "claudeAgent", cwd: workspace },
        ],
        [
          "server.transcribeVoice",
          /not a valid WAV file/,
          {
            provider: "codex",
            cwd: workspace,
            mimeType: "audio/wav",
            sampleRateHz: 24000,
            durationMs: 1,
            audioBase64: "AAAA",
          },
        ],
      ] as const) {
        const name = method + " rejects unsupported input";
        results.push(await call(name, method, payload, undefined, reason));
      }
      // ── Dev server stream + run/stop ───────────────────────────────
      {
        const probe = async (method: string, payload: unknown) => {
          const rpc = rpcs.get(method);
          if (!rpc || !acceptsPayload(rpc, payload)) throw new Error("Invalid scenario: " + method);
          const requiresFailure = [
            "economy.agent",
            "editor.debug.start",
            "cyberSecurity.start",
            "git.handoffThread",
            "git.preparePullRequestThread",
          ].includes(method);
          results.push(
            await call(method, method, payload, undefined, requiresFailure ? "error" : false),
          );
        };
        const checked = (method: string, payload: unknown) => {
          const rpc = rpcs.get(method);
          if (!rpc || !acceptsPayload(rpc, payload)) throw new Error("Invalid scenario: " + method);
          return payload;
        };
        const rejects = async (method: string, payload: unknown, reason: RegExp) => {
          const name = method + " rejects what it cannot do";
          results.push(await call(name, method, checked(method, payload), undefined, reason));
        };
        const works = async (
          method: string,
          payload: unknown,
          verify: (value: unknown) => boolean,
        ) => {
          const expect = (value: unknown) =>
            verify(value) ? null : `unexpected result: ${JSON.stringify(value).slice(0, 400)}`;
          results.push(await call(method, method, checked(method, payload), expect, true));
        };
        /** Debugs a real Node program: stop on its first line, look at it, let it run, end it. */
        const debugProgram = async () => {
          const folder = path.join(home, "debug");
          fs.mkdirSync(folder);
          fs.writeFileSync(
            path.join(folder, "loop.js"),
            "const answer = 42;\nsetInterval(() => answer, 1000);\n",
          );
          const start = {
            cwd: folder,
            request: "launch",
            program: "loop.js",
            args: [],
            port: 0,
            stopOnEntry: true,
            breakpoints: [],
          };
          const started = await callWithValue(
            "debug a program",
            "editor.debug.start",
            checked("editor.debug.start", start),
            undefined,
            true,
          );
          results.push(started.result);
          const sessionId = (started.value as { sessionId?: string } | undefined)?.sessionId;
          if (!sessionId) return;
          const poll = async (event: string) => {
            const input = checked("editor.debug.poll", { sessionId, after: 0 });
            const seen = (value: unknown) =>
              (value as { events: { event: string }[] }).events.some((it) => it.event === event)
                ? null
                : `no ${event} event`;
            const name = `debugger reports ${event}`;
            const deadline = Date.now() + 10_000;
            for (;;) {
              const result = await call(name, "editor.debug.poll", input, seen, true);
              if (result.outcome.kind === "ok" || Date.now() > deadline) {
                results.push(result);
                return;
              }
              await Bun.sleep(50);
            }
          };
          await poll("stopped");
          await works(
            "editor.debug.action",
            { sessionId, action: "stackTrace" },
            (value) =>
              (value as { frames?: { relativePath?: string }[] }).frames?.[0]?.relativePath ===
              "loop.js",
          );
          await works("editor.debug.action", { sessionId, action: "continue" }, () => true);
          await poll("continued");
          await works("editor.debug.action", { sessionId, action: "disconnect" }, () => true);
          await poll("terminated");
        };
        await probe("bootstrap.negotiate", {
          protocolEpoch: 1,
          minRevision: 3,
          maxRevision: 3,
          clientBuild: "1.5.12",
          requiredCapabilities: [],
        });
        const { projects, threads, sidebar, appearance, drafts } = Contracts.DEFAULT_UI_SYNC_STATE;
        const clientId = "conformance-client";
        await local("uiSync.seedIfEmpty", {
          clientId,
          projects,
          threads,
          sidebar,
          appearance,
          drafts,
        });
        await local("uiSync.applyOps", {
          clientId,
          ops: [{ kind: "projects.setExpanded", cwd, expanded: true }],
        });
        const threadId = "missing-thread";
        await probe("economy.agent", { threadId, action: "hibernate" });
        await probe("economy.update", {});
        // What a server has only after something went wrong is written to its database.
        const eventSequence = seedStuckWork(home, seed.projectId, seed.threadId);
        const delivery = { threadId, eventSequence, expectedState: "dead", outcome: "accepted" };
        await rejects(
          "orchestration.reconcileProviderDelivery",
          delivery,
          /^PROVIDER_DELIVERY_RECONCILIATION_CONFLICT:/,
        );
        const blockers = (count: number) =>
          works(
            "orchestration.listProviderDeliveryBlockers",
            { threadId: seed.threadId },
            (value) => (value as unknown[]).length === count,
          );
        await blockers(1);
        await works(
          "orchestration.reconcileProviderDelivery",
          { ...delivery, threadId: seed.threadId },
          (value) => (value as { state: string }).state === "succeeded",
        );
        await blockers(0);
        await probe("orchestration.repairState", {});
        await probe("orchestration.unsubscribeShell", {});
        await probe("orchestration.unsubscribeThread", { threadId });
        await rejects(
          "cyberSecurity.setFindingStatus",
          { projectId: "missing-project", findingId: "missing-finding", status: "open" },
          /That finding no longer exists/,
        );
        await works(
          "cyberSecurity.setFindingStatus",
          { projectId: seed.projectId, findingId: "conformance-finding", status: "resolved" },
          (value) => (value as { status: string }).status === "resolved",
        );
        await works(
          "cyberSecurity.status",
          { projectId: seed.projectId },
          (value) =>
            (value as { assessment: { verdict: string } | null }).assessment?.verdict === "pass",
        );
        await probe("cyberSecurity.start", {
          projectId: "missing-project",
          modelSelection: MODEL_SELECTION,
        });
        // The folder lands in the isolated HOME.
        await probe("learning.prepare", {});
        await probe("library.list", { kind: "image", search: "x", limit: 5 });
        await probe("server.refreshProviders", {});
        const missing = { sessionId: "missing-debug-session" };
        const noSession = /The debug session is not available to this connection/;
        await rejects("editor.debug.action", { ...missing, action: "continue" }, noSession);
        await rejects("editor.debug.poll", { ...missing, after: 0 }, noSession);
        await debugProgram();
        await probe("editor.debug.start", {
          cwd,
          request: "launch",
          program: "missing.js",
          args: [],
          port: 0,
          stopOnEntry: false,
          breakpoints: [],
        });
        await probe("editor.intelligence", {
          cwd,
          relativePath: "fixture.ts",
          documents: [{ relativePath: "fixture.ts", contents: "const value = 1;", version: 1 }],
          operation: "completion",
          offset: 0,
          length: 0,
        });
        await probe("projects.resolveOutOfRootFileReference", {
          cwd,
          relativePath: "../missing.ts",
        });
        await probe("git.githubRepository", { cwd });
        const missingRepo = { cwd: path.join(home, "missing-repo"), reference: "1" };
        await probe("git.preparePullRequestThread", { ...missingRepo, mode: "local" });
        // Where a shell can stand in for `gh`, compareForge also reads a pull request.
        const noFolder = /Working directory not found/;
        await rejects("git.pullRequestSnapshot", missingRepo, noFolder);
        await rejects("git.resolvePullRequest", missingRepo, noFolder);
        await rejects("git.pull", { cwd }, /Current branch has no upstream configured/);
        const checkout = seedPullFixture(home);
        await works(
          "git.pull",
          { cwd: checkout },
          (value) =>
            (value as { status: string }).status === "pulled" &&
            fs.existsSync(path.join(checkout, "pulled.txt")),
        );
        const commit = { action: "commit", commitMessage: "Commit from the fixture" };
        await rejects(
          "git.runStackedAction",
          { ...commit, cwd: path.join(home, "group-hub"), actionId: "no-repository" },
          /^error: Git action failed/,
        );
        fs.writeFileSync(path.join(checkout, "a.txt"), "changed\n");
        await works(
          "git.runStackedAction",
          { ...commit, cwd: checkout, actionId: "commit" },
          () =>
            spawnSync("git", ["log", "-1", "--format=%s"], {
              cwd: checkout,
              encoding: "utf8",
            }).stdout.trim() === commit.commitMessage,
        );
        await probe("git.handoffThread", {
          commandId: "fixture",
          threadId,
          cwd,
          targetMode: "local",
          currentBranch: "main",
          worktreePath: null,
          associatedWorktreePath: null,
          associatedWorktreeBranch: null,
          associatedWorktreeRef: null,
          preferredLocalBranch: null,
          preferredWorktreeBaseBranch: null,
          preferredNewWorktreeName: null,
        });
        // Neither platform can touch an iOS simulator. Computer input additionally
        // requires the explicit fake backend and no host socket (stripped above).
        if (process.platform === "win32" || process.platform === "linux") {
          const udid = "conformance-missing-device";
          for (const [action, params] of Object.entries({
            attach: { threadId },
            boot: {},
            installApp: { appPath: path.join(home, "missing.app") },
            keyEvent: { keyCode: 1, modifiers: [], direction: "up" },
            launchApp: { bundleId: "invalid.example" },
            openUrl: { url: "https://example.invalid" },
            pressButton: { button: "home" },
            screenshot: {},
            scrollToElement: { label: "fixture" },
            shutdown: {},
            startRecording: {},
            stopRecording: {},
            swipe: { fromX: 1, fromY: 1, toX: 2, toY: 2, durationMs: 200 },
            tap: { x: 1, y: 1 },
            typeText: { text: "test" },
          }))
            await rejects("device." + action, { udid, ...params }, NO_SIMULATOR!);
          await rejects("device.detach", { threadId }, NO_SIMULATOR!);
          for (const input of [{ includeScreenshot: true }, { includeText: true }])
            await works(
              "computer.getState",
              { ...input, windowId: FAKE_WINDOW_ID },
              (value) => (value as { windows: unknown[] }).windows.length === 1,
            );
          // Only exercise input against the explicitly selected in-memory backend.
          if (env.SAINT_COMPUTER_BACKEND === "fake") {
            const point = { x: 1, y: 1 };
            for (const [action, params] of Object.entries({
              provision: {},
              setControlEnabled: { threadId: seed.threadId, enabled: true },
              click: point,
              doubleClick: point,
              drag: { from: point, to: { x: 2, y: 2 } },
              hotkey: { keys: ["Escape"] },
              "input.click": point,
              "input.key": { key: "Escape" },
              "input.scroll": { ...point, deltaX: 0, deltaY: 1 },
              launchApp: { app: "fixture.invalid" },
              moveCursor: point,
              performAction: { ...point, action: "press" },
              pressKey: { key: "Escape" },
              rightClick: point,
              scroll: { deltaX: 0, deltaY: 1 },
              selectText: { ...point, start: 0, length: 1 },
              setValue: { ...point, value: "fixture" },
              typeText: { text: "test" },
            }))
              await probe("computer." + action, params);
          }
        }
      }
      const devStream = socket.openStream("projects.subscribeDevServerEvents", {});
      await devStream.waitFor((items) =>
        items.some((e) => (e as { type?: string }).type === "snapshot"),
      );
      results.push(
        await call(
          "projects.runDevServer",
          "projects.runDevServer",
          { projectId: seed.projectId, cwd: seed.cwd, command: "sleep 30" },
          undefined,
          true,
        ),
        await call(
          "projects.stopDevServer",
          "projects.stopDevServer",
          { projectId: seed.projectId },
          (value) =>
            (value as { stopped?: boolean })?.stopped === true ? null : "expected stopped=true",
          true,
        ),
      );
      await devStream.waitFor(
        (items) =>
          items.some((e) => (e as { type?: string }).type === "upserted") &&
          items.some((e) => (e as { type?: string }).type === "removed"),
      );
      devStream.close();
      results.push(
        validateStreamChunks(
          "projects.subscribeDevServerEvents emits valid snapshot, upserted, removed",
          "projects.subscribeDevServerEvents",
          rpcs.get("projects.subscribeDevServerEvents")!,
          devStream,
          (items) => {
            const types = items.map((e) => (e as { type?: string }).type);
            if (!types.includes("snapshot")) return "missing snapshot";
            if (!types.includes("upserted")) return "missing upserted";
            if (!types.includes("removed")) return "missing removed";
            return null;
          },
        ),
      );
    }

    socket.close();
  } catch (error) {
    if (!reference) throw error;
    results.push({
      name: "incomplete run",
      method: "-",
      outcome: { kind: "mismatch", detail: String(error) },
    });
    console.error(
      entry ? "TypeScript comparison incomplete" : "Rust comparison incomplete",
      String(error).slice(0, 140),
    );
  } finally {
    desktop.close();
    const exited =
      child.exitCode !== null
        ? Promise.resolve()
        : new Promise<void>((resolve) => {
            const timer = setTimeout(() => {
              try {
                child.kill("SIGKILL");
              } catch {
                // Already exited.
              }
              resolve();
            }, 3_000);
            child.once("exit", () => {
              clearTimeout(timer);
              resolve();
            });
          });
    try {
      child.stdin?.end();
    } catch {
      // Already exited.
    }
    await exited;
    try {
      // Windows may still hold a descendant's cwd after the server exits.
      const deadline = Date.now() + 35_000;
      for (;;) {
        try {
          await fs.promises.rm(root, { recursive: true, force: true });
          break;
        } catch (error) {
          const code = (error as NodeJS.ErrnoException).code;
          if (
            Date.now() >= deadline ||
            (code !== "EBUSY" && code !== "EPERM" && code !== "ENOTEMPTY")
          )
            throw error;
          await new Promise((resolve) => setTimeout(resolve, 250));
        }
      }
    } catch (error) {
      console.warn(`Warning: failed to remove temp dir ${home}: ${String(error)}`);
    }
    if (stderr.includes("panicked")) {
      results.push({
        name: "server did not panic",
        method: "-",
        outcome: { kind: "mismatch", detail: stderr.slice(-2_000) },
      });
    }
  }
  return results;
}

const nativeSamples: Sample[] = [];
const results = await run(nativeSamples);
results.push(...(await run(nativeSamples, undefined, true)));
if (reference) {
  const previous: Sample[] = [];
  const legacyResults = await run(previous, reference);
  legacyResults.push(...(await run(previous, reference, true)));
  const unmatched = previous.slice();
  const rows = nativeSamples.map((sample) => {
    const index = unmatched.findIndex(
      (old) => old.method === sample.method && old.name === sample.name,
    );
    const old = index === -1 ? undefined : unmatched.splice(index, 1)[0];
    const outcome = !old
      ? "rust-only"
      : old.input !== sample.input
        ? "different-input"
        : old.kind === "timeout" || sample.kind === "timeout"
          ? "timeout"
          : old.kind !== sample.kind
            ? "different-outcome"
            : old.kind === "silent"
              ? "no-events"
              : old.output !== sample.output
                ? "different-output"
                : sample.kind === "Failure"
                  ? "same-error"
                  : "matched";
    return {
      name: sample.name,
      method: sample.method,
      typescript: old?.kind ?? null,
      rust: sample.kind,
      outcome,
    };
  });
  const cases = [
    ...rows,
    ...unmatched.map((old) => ({
      method: old.method,
      name: old.name,
      typescript: old.kind,
      rust: null,
      outcome: "typescript-only",
    })),
  ];
  const untested = [...collectRpcs().keys()]
    .filter((m) => !cases.some((c) => c.method === m))
    .sort();
  if (DUMP) {
    const pair = (sample: Sample) => ({
      name: sample.name,
      method: sample.method,
      ...(sample.value as object),
    });
    fs.writeFileSync(
      DUMP,
      `${JSON.stringify({ typescript: previous.map(pair), rust: nativeSamples.map(pair) }, null, 2)}\n`,
    );
  }
  const checks = (items: CaseResult[]) =>
    items.map(({ method, name, outcome }) => ({ method, name, result: outcome.kind }));
  console.log(
    JSON.stringify(
      { cases, untested, typescript: checks(legacyResults), rust: checks(results) },
      null,
      2,
    ),
  );
  process.exit(
    untested.length ||
      cases.some((c) => c.outcome !== "matched") ||
      [...results, ...legacyResults].some((c) => c.outcome.kind !== "ok")
      ? 1
      : 0,
  );
}
const counts = new Map<string, number>();
for (const result of results)
  counts.set(result.outcome.kind, (counts.get(result.outcome.kind) ?? 0) + 1);

if (AS_JSON) {
  console.log(JSON.stringify(results, null, 2));
} else {
  for (const result of results) {
    if (result.outcome.kind === "ok") continue;
    const label =
      result.name === result.method ? result.method : `${result.name} (${result.method})`;
    console.log(
      `[${result.outcome.kind.toUpperCase()}] ${label}\n    ${result.outcome.detail.replace(/\n/g, "\n    ")}`,
    );
  }
  console.log(
    `\n${results.length} checks: ${[...counts].map(([kind, count]) => `${count} ${kind}`).join(", ")}`,
  );
}
const failed = results.some(
  (result) =>
    result.outcome.kind === "mismatch" ||
    result.outcome.kind === "timeout" ||
    (result.outcome.kind === "rpc-error" &&
      !(process.platform === "darwin" && result.method.startsWith("device."))),
);
process.exit(failed ? 1 : 0);
