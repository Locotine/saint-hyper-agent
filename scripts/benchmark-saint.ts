// FILE: benchmark-saint.ts
// Purpose: Runs the task suite through a Saint server binary and records cost, model calls and
//          how many tasks were solved, so two Saint versions can be compared.
// Usage:   node scripts/benchmark-saint.ts --server <binary> --model <model> --max-cost-usd 2
//          node scripts/benchmark-saint.ts --compare <before.json> <after.json>
//          See benchmarks/fast-harness/README.md.

import { execFileSync, spawn, spawnSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { parseArgs } from "node:util";

import {
  type BenchmarkResult,
  type BenchmarkRun,
  type BenchmarkTask,
  type BenchmarkTokens,
  checkTask,
  compareResults,
  prepareWorkspace,
  stepsOf,
  suiteHash,
  summarize,
  worth,
  writeTaskFiles,
} from "./lib/saint-benchmark.ts";

const repoRoot = path.resolve(import.meta.dirname, "..");
const suites = path.join(repoRoot, "benchmarks/fast-harness/tasks");

const { values: options, positionals } = parseArgs({
  allowPositionals: true,
  options: {
    compare: { type: "boolean", default: false },
    server: { type: "string" },
    label: { type: "string" },
    provider: { type: "string", default: "claudeAgent" },
    model: { type: "string" },
    effort: { type: "string" },
    repeat: { type: "string", default: "1" },
    suite: { type: "string", default: "suite" },
    tasks: { type: "string" },
    group: { type: "string", default: "all" },
    parallel: { type: "string", default: "1" },
    "max-cost-usd": { type: "string" },
    "timeout-minutes": { type: "string", default: "10" },
    out: { type: "string" },
    fake: { type: "boolean", default: false },
  },
});

function usage(message: string): never {
  console.error(`${message}\nSee benchmarks/fast-harness/README.md.`);
  process.exit(2);
}

function positive(name: "repeat" | "parallel" | "max-cost-usd" | "timeout-minutes"): number {
  const value = Number(options[name]);
  if (!Number.isFinite(value) || value <= 0) usage(`--${name} needs a number above 0.`);
  return value;
}

type Json = Record<string, any>;

interface SaintServer {
  readonly version: string;
  readonly call: (tag: string, payload?: Json) => Promise<any>;
  readonly stop: () => Promise<void>;
}

function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const probe = net.createServer();
    probe.once("error", reject);
    probe.listen(0, "127.0.0.1", () => {
      const { port } = probe.address() as net.AddressInfo;
      probe.close(() => resolve(port));
    });
  });
}

/** Starts the binary on its own home and port; the user's Saint data is never opened. */
async function startServer(binary: string, scratch: string): Promise<SaintServer> {
  const home = path.join(scratch, "home");
  const statics = path.join(scratch, "static");
  fs.mkdirSync(home, { recursive: true });
  writeTaskFiles(statics, { "index.html": "" });
  // A Saint that runs this script must not leak its own settings into the measured one.
  const env = Object.fromEntries(
    Object.entries(process.env).filter(([name]) => !/^(?:SAINT|CLAUDECODE|CLAUDE_CODE)/.test(name)),
  );
  if (options.fake) Object.assign(env, { HOME: home, USERPROFILE: home, CLAUDE_CONFIG_DIR: home });
  const port = await freePort();
  const child = spawn(
    binary,
    ["--no-browser", "--host", "127.0.0.1", "--port", String(port), "--static-dir", statics],
    {
      cwd: scratch,
      env: {
        ...env,
        SAINT_HOME: home,
        SAINT_STATE_DIR: home,
        SAINT_NO_BROWSER: "1",
        // The server ends when this pipe closes, on every system.
        SAINT_DESKTOP_PARENT_STDIN: "1",
        RUST_LOG: "warn",
      },
      stdio: ["pipe", "ignore", "pipe"],
      windowsHide: true,
    },
  );
  let log = "";
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", (text: string) => (log = (log + text).slice(-4_000)));
  const exited = new Promise<void>((resolve) => {
    child.once("error", (error) => {
      log += error.message;
      resolve();
    });
    child.once("exit", () => resolve());
  });
  let running = true;
  void exited.then(() => (running = false));
  const stop = async () => {
    child.stdin.end();
    const force = setTimeout(() => child.kill("SIGKILL"), 10_000);
    await exited;
    clearTimeout(force);
  };

  let health: Json | null = null;
  const deadline = Date.now() + 30_000;
  while (!health) {
    if (!running || Date.now() > deadline) {
      await stop();
      throw new Error(`The server did not start.\n${log}`);
    }
    health = await fetch(`http://127.0.0.1:${port}/health`)
      .then(async (response) => (response.ok ? ((await response.json()) as Json) : null))
      .catch(() => null);
    if (!health) await new Promise((resolve) => setTimeout(resolve, 100));
  }

  const waiting = new Map<string, { resolve(value: any): void; reject(error: Error): void }>();
  const socket = new WebSocket(`ws://127.0.0.1:${port}/ws?${await negotiate(port)}`);
  socket.addEventListener("message", (event) => {
    const frames = [JSON.parse(String(event.data))].flat() as Json[];
    for (const frame of frames) {
      const entry = frame._tag === "Exit" ? waiting.get(String(frame.requestId)) : undefined;
      if (!entry) continue;
      waiting.delete(String(frame.requestId));
      if (frame.exit?._tag === "Success") entry.resolve(frame.exit.value);
      else entry.reject(new Error(JSON.stringify(frame.exit).slice(0, 500)));
    }
  });
  socket.addEventListener("close", () => {
    for (const entry of waiting.values()) entry.reject(new Error(`Saint disconnected.\n${log}`));
    waiting.clear();
  });
  await new Promise<void>((resolve, reject) => {
    socket.addEventListener("open", () => resolve(), { once: true });
    socket.addEventListener("error", () => reject(new Error("Could not connect to Saint.")), {
      once: true,
    });
  });
  let nextId = 0;
  return {
    version: String(health.version),
    call: (tag, payload = {}) =>
      new Promise((resolve, reject) => {
        const id = String((nextId += 1));
        waiting.set(id, { resolve, reject });
        socket.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
      }),
    stop: async () => {
      socket.close();
      await stop();
    },
  };
}

const CLIENT = "x-saint-client-build=benchmark&x-saint-protocol-epoch=1";

async function negotiate(port: number): Promise<string> {
  const range = "x-saint-protocol-min-revision=3&x-saint-protocol-max-revision=3";
  const response = await fetch(`http://127.0.0.1:${port}/ws/negotiate?${CLIENT}&${range}`);
  const answer = (await response.json()) as Json;
  if (answer.negotiatedRevision !== 3) {
    throw new Error(`This Saint speaks another protocol: ${JSON.stringify(answer).slice(0, 300)}`);
  }
  return `${CLIENT}&x-saint-protocol-revision=3&x-saint-server-instance=${answer.serverInstanceId}`;
}

/** A CLI that solves each task from the suite, for trying the benchmark without a model. */
function installFakeClaude(scratch: string): string {
  const script = path.join(repoRoot, "benchmarks/fast-harness/fake-claude.mjs");
  const windows = process.platform === "win32";
  const launcher = path.join(scratch, windows ? "claude.exe" : "claude");
  if (windows) {
    // cmd.exe cannot pass on arguments that span lines, so a .cmd launcher does not do.
    const built = spawnSync(`bun build --compile "${script}" --outfile "${launcher}"`, {
      cwd: repoRoot,
      encoding: "utf8",
      shell: true,
      windowsHide: true,
    });
    if (built.status !== 0) throw new Error(`Could not build the fake CLI.\n${built.stderr}`);
  } else {
    fs.writeFileSync(launcher, `#!/bin/sh\nexec "${process.execPath}" "${script}" "$@"\n`, {
      mode: 0o755,
    });
  }
  return launcher;
}

/**
 * The requests Claude made in `workspace` and their tokens, from its own session files. Saint
 * does not store them, and older versions have to be measured the same way.
 */
function modelUse(
  workspace: string,
  claudeHome: string,
): { calls: number; tokens: BenchmarkTokens } | null {
  if (options.provider !== "claudeAgent") return null;
  const folder = fs.realpathSync.native(workspace).replaceAll(/[^A-Za-z0-9]/g, "-");
  const sessions = path.join(claudeHome, "projects", folder);
  if (!fs.existsSync(sessions)) return null;
  const requests = new Map<string, Json>();
  for (const name of fs.readdirSync(sessions, { recursive: true, encoding: "utf8" })) {
    if (!name.endsWith(".jsonl")) continue;
    for (const line of fs.readFileSync(path.join(sessions, name), "utf8").split("\n")) {
      if (!line.includes('"assistant"')) continue;
      try {
        const entry = JSON.parse(line) as Json;
        if (entry.type === "assistant" && entry.message?.id) {
          requests.set(entry.message.id, entry.message.usage ?? {});
        }
      } catch {
        // The last line may be cut off while Claude still writes it.
      }
    }
  }
  if (requests.size === 0) return null;
  const total = (field: string) =>
    [...requests.values()].reduce((sum, usage) => sum + (usage[field] ?? 0), 0);
  return {
    calls: requests.size,
    tokens: {
      input: total("input_tokens"),
      cacheRead: total("cache_read_input_tokens"),
      cacheWrite: total("cache_creation_input_tokens"),
      output: total("output_tokens"),
    },
  };
}

async function runTask(
  server: SaintServer,
  task: BenchmarkTask,
  workspace: string,
  claudeHome: string,
): Promise<BenchmarkRun> {
  prepareWorkspace(task, workspace);
  const git = (...args: string[]) =>
    execFileSync("git", args, {
      cwd: workspace,
      // A failure then says what git said.
      stdio: ["ignore", "ignore", "pipe"],
      windowsHide: true,
    });
  git("init", "-b", "main");
  git("add", ".");
  git("-c", "user.name=Benchmark", "-c", "user.email=benchmark@localhost", "commit", "-m", "start");

  const [projectId, threadId] = [randomUUID(), randomUUID()];
  const dispatch = (command: Json) =>
    server.call("orchestration.dispatchCommand", {
      commandId: randomUUID(),
      createdAt: new Date().toISOString(),
      ...command,
    });
  const modelSelection = {
    provider: options.provider,
    model: options.model,
    ...(options.effort ? { options: { effort: options.effort } } : {}),
  };
  await dispatch({ type: "project.create", projectId, title: task.id, workspaceRoot: workspace });
  await dispatch({
    type: "thread.create",
    threadId,
    projectId,
    title: task.id,
    modelSelection,
    runtimeMode: "full-access",
    interactionMode: "default",
    branch: null,
    worktreePath: null,
  });

  let seconds = 0;
  let toolCalls = 0;
  let costUsd: number | null = 0;
  let failure: string | null = null;
  const answered = new Set<string>();
  for (const [index, step] of stepsOf(task).entries()) {
    if (step.pauseSeconds && !options.fake) {
      await new Promise((resolve) => setTimeout(resolve, step.pauseSeconds! * 1000));
    }
    const started = performance.now();
    await dispatch({
      type: "thread.turn.start",
      threadId,
      message: { messageId: randomUUID(), role: "user", text: step.prompt, attachments: [] },
      modelSelection,
      runtimeMode: "full-access",
      interactionMode: "default",
    });
    const deadline = started + positive("timeout-minutes") * 60_000;
    let thread: Json = {};
    let completed: Json | undefined;
    while (!completed && performance.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, 100));
      const snapshot = await server.call("orchestration.getThreadDetailSnapshot", { threadId });
      thread = snapshot?.thread ?? snapshot ?? {};
      completed = ((thread.activities ?? []) as Json[]).filter(
        (activity) => activity.kind === "turn.completed",
      )[index];
      for (const { kind, payload } of (thread.activities ?? []) as Json[]) {
        if (kind !== "user-input.requested" || answered.has(payload.requestId)) continue;
        answered.add(payload.requestId);
        // Nobody sits here: the first choice, which is the one the model recommends.
        const answers = Object.fromEntries(
          (payload.questions as Json[]).map(({ id, options: choices }) => [
            id,
            choices?.[0]?.label ?? "Do what you think is best.",
          ]),
        );
        await dispatch({
          type: "thread.user-input.respond",
          threadId,
          requestId: payload.requestId,
          answers,
        });
      }
    }
    seconds += (performance.now() - started) / 1000;
    if (!completed) await dispatch({ type: "thread.turn.interrupt", threadId }).catch(() => {});

    const activities = (thread.activities ?? []) as Json[];
    toolCalls = activities.filter((activity) => activity.kind === "tool.completed").length;
    const messages = (thread.messages ?? []) as Json[];
    const asked = messages.findLastIndex((message) => message.role === "user");
    const reply = messages
      .slice(asked + 1)
      .filter((message) => message.role === "assistant")
      .map((message) => message.text)
      .join("\n");
    const cost = completed?.payload?.totalCostUsd;
    costUsd = costUsd === null || typeof cost !== "number" ? null : costUsd + cost;
    const state = completed?.payload?.state;
    failure = !completed
      ? "The turn did not end in time"
      : state !== undefined && state !== "completed"
        ? `The turn ended as ${state}: ${completed.payload.errorMessage ?? "no reason given"}`
        : await checkTask(step, workspace, reply);
    if (failure !== null) {
      if (index > 0) failure = `Message ${index + 1}: ${failure}`;
      break;
    }
  }
  const use = modelUse(workspace, claudeHome);
  return {
    task: task.id,
    passed: failure === null,
    ...(failure === null ? {} : { failure }),
    costUsd,
    modelCalls: use?.calls ?? null,
    toolCalls,
    seconds,
    tokens: use?.tokens ?? null,
    ...(task.group === "held-out" ? { heldOut: true } : {}),
  };
}

async function measure(): Promise<void> {
  if (!options.server) usage("--server needs the path of a saint-server binary.");
  if (options.fake) options.model ??= "claude-fake";
  if (!options.model) usage("--model needs the model that every compared version will use.");
  if (!options.fake && options["max-cost-usd"] === undefined) {
    usage("A real model costs money: --max-cost-usd says when to stop.");
  }
  const limit = options.fake ? Infinity : positive("max-cost-usd");
  const repeat = Math.ceil(positive("repeat"));
  const suitePath = path.join(suites, `${path.basename(options.suite)}.json`);
  if (!fs.existsSync(suitePath)) usage(`There is no suite "${options.suite}".`);
  const all = (JSON.parse(fs.readFileSync(suitePath, "utf8")) as { tasks: BenchmarkTask[] }).tasks;
  const wanted = options.tasks?.split(",");
  const unknown = wanted?.filter((id) => !all.some((task) => task.id === id)) ?? [];
  if (unknown.length > 0) usage(`Unknown tasks: ${unknown.join(", ")}`);
  if (!["all", "tuned", "held-out"].includes(options.group)) usage("--group is tuned or held-out.");
  const tasks = all.filter(
    (task) =>
      (!wanted || wanted.includes(task.id)) &&
      (options.group === "all" || (options.group === "held-out") === (task.group === "held-out")),
  );

  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "saint-benchmark-"));
  const claudeHome = options.fake
    ? path.join(scratch, "home")
    : (process.env.CLAUDE_CONFIG_DIR ?? path.join(os.homedir(), ".claude"));
  let server: SaintServer | undefined;
  try {
    const fake = options.fake ? installFakeClaude(scratch) : null;
    server = await startServer(path.resolve(options.server), scratch);
    if (fake) fs.copyFileSync(suitePath, path.join(claudeHome, "suite.json"));
    if (fake) {
      await server.call("server.updateSettings", {
        providers: { claudeAgent: { enabled: true, binaryPath: fake } },
      });
    }
    const runs: BenchmarkRun[] = [];
    let spent = 0;
    let stoppedEarly = false;
    // Round by round, so a stop at the limit leaves every task with about as many runs.
    const queue = Array.from({ length: repeat }, (_, at) => at + 1).flatMap((round) =>
      tasks.map((task) => ({ round, task })),
    );
    const work = async () => {
      for (let next = queue.shift(); next; next = queue.shift()) {
        const { round, task } = next;
        if (spent >= limit) {
          stoppedEarly = true;
          return;
        }
        const workspace = path.join(scratch, `${task.id}-${round}`);
        const run = await runTask(server!, task, workspace, claudeHome);
        runs.push(run);
        spent += run.costUsd ?? 0;
        const cost = run.costUsd === null ? "cost unknown" : `$${run.costUsd.toFixed(4)}`;
        const outcome = run.passed ? "PASS" : "FAIL";
        console.log(
          `${outcome} ${task.id} #${round}  ${cost}  ${run.modelCalls ?? "?"} model calls  ` +
            `${run.toolCalls} tool calls  ${run.seconds.toFixed(1)} s` +
            (run.failure ? `\n     ${run.failure}` : ""),
        );
      }
    };
    await Promise.all(Array.from({ length: Math.ceil(positive("parallel")) }, work));
    const result: BenchmarkResult = {
      label: options.label ?? `v${server.version}`,
      serverVersion: server.version,
      provider: options.provider,
      model: options.model,
      effort: options.effort ?? null,
      fake: options.fake,
      suite: suiteHash(all),
      stoppedEarly,
      runs,
    };
    const total = summarize(runs);
    console.log(
      `\n${total.passed}/${total.runs} passed, $${spent.toFixed(4)} spent, V ${worth(runs)?.toFixed(3) ?? "?"}.`,
    );
    if (stoppedEarly) console.log("Stopped at the cost limit.");
    if (options.out) {
      fs.mkdirSync(path.dirname(path.resolve(options.out)), { recursive: true });
      fs.writeFileSync(options.out, `${JSON.stringify(result, null, 2)}\n`);
      console.log(`Saved ${options.out}`);
    }
  } finally {
    await server?.stop();
    fs.rmSync(scratch, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
  }
}

if (options.compare) {
  const [before, after] = positionals.map(
    (file) => JSON.parse(fs.readFileSync(file, "utf8")) as BenchmarkResult,
  );
  if (!before || !after) usage("--compare needs two result files.");
  console.log(compareResults(before, after));
} else {
  await measure();
}
