// FILE: saint-benchmark.ts
// Purpose: Tasks, checks and comparison behind `scripts/benchmark-saint.ts`.

import { execFile } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { pathToFileURL } from "node:url";

/** Text to replace, wherever it occurs, by file. */
type BenchmarkEdits = Readonly<Record<string, readonly (readonly [string, string])[]>>;

/** One message of the user, and how to tell that it was done. */
export interface BenchmarkStep {
  readonly prompt: string;
  /** How long the user stays away before this message. It does not count as time. */
  readonly pauseSeconds?: number;
  /** Module code run in the workspace after the turn. `root` is its URL, `read` reads a file. */
  readonly check?: string;
  /** Text the reply has to contain. */
  readonly answer?: string;
  readonly solution: {
    readonly edits?: BenchmarkEdits;
    readonly files?: Readonly<Record<string, string>>;
    readonly reply?: string;
  };
}

export interface BenchmarkTask extends BenchmarkStep {
  readonly id: string;
  /** `held-out` tasks only confirm a result; nobody tunes Saint with them. */
  readonly group?: "held-out";
  /**
   * What the workspace starts from: a folder of `fixtures/`, or `package:<name>` for the source of
   * a package `packages/shared` depends on. `edits` and `files` go over it.
   */
  readonly fixture?: string;
  readonly edits?: BenchmarkEdits;
  readonly files: Readonly<Record<string, string>>;
  /** The next messages of the same chat. */
  readonly then?: readonly BenchmarkStep[];
}

export const stepsOf = (task: BenchmarkTask): readonly BenchmarkStep[] => [
  task,
  ...(task.then ?? []),
];

const fixtures = path.resolve(import.meta.dirname, "../../benchmarks/fast-harness/fixtures");

/** The files of a fixture: where each belongs in the workspace, and where it is. */
function fixtureFiles(name: string): readonly (readonly [string, string])[] {
  const installed = name.startsWith("package:") ? name.slice("package:".length) : null;
  const shared = path.resolve(import.meta.dirname, "../../packages/shared/package.json");
  const root = installed
    ? path.join(path.dirname(createRequire(shared).resolve(`${installed}/package.json`)), "dist")
    : path.join(fixtures, name);
  const files = fs.readdirSync(root, { recursive: true, encoding: "utf8" });
  return files
    .map((entry) => entry.replaceAll("\\", "/"))
    .sort()
    .filter((file) => fs.statSync(path.join(root, file)).isFile())
    .map((file) => [installed ? `src/${file}` : file, path.join(root, file)]);
}

export function prepareWorkspace(task: BenchmarkTask, root: string): void {
  for (const [file, source] of task.fixture ? fixtureFiles(task.fixture) : []) {
    fs.mkdirSync(path.dirname(path.join(root, file)), { recursive: true });
    fs.copyFileSync(source, path.join(root, file));
  }
  writeTaskFiles(root, task.files);
  editTaskFiles(root, task.edits);
}

/** Identifies the tasks of a result: results of different tasks cannot be compared. */
export function suiteHash(tasks: readonly BenchmarkTask[]): string {
  const hash = createHash("sha256").update(JSON.stringify(tasks));
  for (const name of [...new Set(tasks.flatMap((task) => task.fixture ?? []))].sort()) {
    for (const [file, full] of fixtureFiles(name)) {
      hash.update(`\0${file}\0`).update(fs.readFileSync(full, "utf8").replaceAll("\r\n", "\n"));
    }
  }
  return hash.digest("hex").slice(0, 16);
}

/** What the provider billed, in tokens; the four never overlap. */
export interface BenchmarkTokens {
  readonly input: number;
  readonly cacheRead: number;
  readonly cacheWrite: number;
  readonly output: number;
}

export interface BenchmarkRun {
  readonly task: string;
  readonly passed: boolean;
  /** Why it did not pass. */
  readonly failure?: string;
  /** Null when the provider reports no cost. */
  readonly costUsd: number | null;
  /** Requests to the model; null when they cannot be counted for this provider. */
  readonly modelCalls: number | null;
  readonly toolCalls: number;
  /** From sending each message to the end of its turn, without pauses and checks. */
  readonly seconds: number;
  /** Null when the provider keeps no record this script can read. */
  readonly tokens?: BenchmarkTokens | null;
  readonly heldOut?: boolean;
}

export interface BenchmarkResult {
  readonly label: string;
  readonly serverVersion: string;
  readonly provider: string;
  readonly model: string;
  readonly effort: string | null;
  readonly fake: boolean;
  /** `suiteHash` of the suite it ran. */
  readonly suite?: string;
  /** Set when the cost limit ended the benchmark early. */
  readonly stoppedEarly: boolean;
  readonly runs: readonly BenchmarkRun[];
}

export interface BenchmarkSummary {
  readonly runs: number;
  readonly passed: number;
  readonly costUsd: number | null;
  readonly modelCalls: number | null;
  readonly toolCalls: number | null;
  readonly seconds: number | null;
}

export function writeTaskFiles(root: string, files: Readonly<Record<string, string>>): void {
  for (const [name, content] of Object.entries(files)) {
    const file = path.join(root, name);
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, content);
  }
}

export function editTaskFiles(root: string, edits: BenchmarkEdits = {}): void {
  for (const [name, replacements] of Object.entries(edits)) {
    const file = path.join(root, name);
    let text = fs.readFileSync(file, "utf8").replaceAll("\r\n", "\n");
    for (const [before, after] of replacements) {
      if (!text.includes(before)) throw new Error(`${name} does not contain "${before}"`);
      text = text.replaceAll(before, () => after);
    }
    fs.writeFileSync(file, text);
  }
}

/** Runs the task's check. Returns why it failed, or null when the task is solved. */
export async function checkTask(
  task: Pick<BenchmarkStep, "check" | "answer">,
  root: string,
  reply: string,
): Promise<string | null> {
  if (task.answer !== undefined && !reply.includes(task.answer)) {
    return `The reply does not contain "${task.answer}"`;
  }
  if (task.check === undefined) return null;
  // Editors on Windows may write CRLF; that is not what a task is about.
  const code = `import { readFileSync } from "node:fs";
const root = ${JSON.stringify(`${pathToFileURL(root).href}/`)};
const read = (file) => readFileSync(new URL(file, root), "utf8").replaceAll("\\r\\n", "\\n");
${task.check}`;
  return new Promise((resolve) => {
    execFile(
      process.execPath,
      ["--input-type=module", "-e", code],
      { cwd: root, timeout: 60_000, windowsHide: true },
      (error, _stdout, stderr) => {
        if (!error) return resolve(null);
        // With what was compared, or a rare failure cannot be explained afterwards.
        const at = stderr.search(/^\S*Error\b/m);
        const reason = stderr
          .slice(at)
          .split(/\n\s+at /)[0]!
          .trim();
        resolve(at < 0 ? error.message.split("\n")[0]! : reason.slice(0, 2_000));
      },
    );
  });
}

/** The mean of the known values; null as soon as one is unknown, so a gap is never hidden. */
function mean(values: readonly (number | null)[]): number | null {
  if (values.length === 0 || values.includes(null)) return null;
  return values.reduce<number>((sum, value) => sum + value!, 0) / values.length;
}

export function summarize(runs: readonly BenchmarkRun[]): BenchmarkSummary {
  return {
    runs: runs.length,
    passed: runs.filter((run) => run.passed).length,
    costUsd: mean(runs.map((run) => run.costUsd)),
    modelCalls: mean(runs.map((run) => run.modelCalls)),
    toolCalls: mean(runs.map((run) => run.toolCalls)),
    seconds: mean(runs.map((run) => run.seconds)),
  };
}

/**
 * How much verified work one dollar and one second buy, per run: passed / (USD × seconds) with
 * the means of both. Null when a cost is unknown.
 */
export function worth(runs: readonly BenchmarkRun[]): number | null {
  const { passed, costUsd, seconds } = summarize(runs);
  if (!costUsd || !seconds) return null;
  return passed / runs.length / (costUsd * seconds);
}

/** Where 95% of the ratios of `worth` lie when the runs of every task are drawn again. */
function worthRange(
  before: readonly (readonly BenchmarkRun[])[],
  after: readonly (readonly BenchmarkRun[])[],
): readonly [number, number] | null {
  let seed = 1;
  const random = () => (seed = (seed * 48_271) % 2_147_483_647) / 2_147_483_647;
  const draw = (tasks: readonly (readonly BenchmarkRun[])[]) =>
    tasks.flatMap((runs) => runs.map(() => runs[Math.floor(random() * runs.length)]!));
  const ratios: number[] = [];
  for (let round = 0; round < 2_000; round += 1) {
    const [a, b] = [worth(draw(before)), worth(draw(after))];
    if (a && b !== null) ratios.push(b / a);
  }
  if (ratios.length === 0) return null;
  ratios.sort((a, b) => a - b);
  return [ratios[Math.floor(ratios.length * 0.025)]!, ratios[Math.floor(ratios.length * 0.975)]!];
}

const show = (value: number | null, digits: number) =>
  value === null ? "?" : value.toFixed(digits);

function change(before: number | null, after: number | null, digits: number): string {
  const values = `${show(before, digits)} → ${show(after, digits)}`;
  if (before === null || after === null || before === 0) return values;
  const percent = Math.round((after / before - 1) * 100);
  return `${values} (${percent > 0 ? "+" : ""}${percent}%)`;
}

/** Fewer runs than this say little: the same model solves a task differently each time. */
const RELIABLE_RUNS = 5;

/** A Markdown table of two results over the tasks both of them ran. */
export function compareResults(before: BenchmarkResult, after: BenchmarkResult): string {
  const notes: string[] = [];
  for (const field of ["provider", "model", "effort", "fake", "suite"] as const) {
    if (before[field] !== after[field]) {
      notes.push(`Not comparable: ${field} is ${before[field]} and ${after[field]}.`);
    }
  }
  const ids = [...new Set(before.runs.map((run) => run.task))].filter((id) =>
    after.runs.some((run) => run.task === id),
  );
  const row = (name: string, left: readonly BenchmarkRun[], right: readonly BenchmarkRun[]) => {
    const [a, b] = [summarize(left), summarize(right)];
    const cells = [
      name,
      `${a.passed}/${a.runs} → ${b.passed}/${b.runs}`,
      change(a.costUsd, b.costUsd, 4),
      change(a.modelCalls, b.modelCalls, 1),
      change(a.toolCalls, b.toolCalls, 1),
      change(a.seconds, b.seconds, 1),
    ];
    return `| ${cells.join(" | ")} |`;
  };
  const of = (result: BenchmarkResult, id: string) => result.runs.filter((run) => run.task === id);
  const shared = (result: BenchmarkResult) => result.runs.filter((run) => ids.includes(run.task));

  if (ids.some((id) => of(before, id).length !== of(after, id).length)) {
    notes.push("The two results ran some tasks a different number of times.");
  }
  if (ids.some((id) => Math.min(of(before, id).length, of(after, id).length) < RELIABLE_RUNS)) {
    notes.push(`Fewer than ${RELIABLE_RUNS} runs per task: small differences are chance.`);
  }
  const skipped = new Set([...before.runs, ...after.runs].map((run) => run.task)).size - ids.length;
  if (skipped > 0)
    notes.push(`${skipped} task(s) ran in only one of the results and are left out.`);

  const held = new Set(
    after.runs.filter((run) => run.heldOut && ids.includes(run.task)).map((run) => run.task),
  );
  const groups = [
    { name: "**All, mean per run**", tasks: ids },
    ...(held.size > 0 && held.size < ids.length
      ? [
          { name: "Tuned on", tasks: ids.filter((id) => !held.has(id)) },
          { name: "Held out", tasks: [...held] },
        ]
      : []),
  ];
  const runsOf = (result: BenchmarkResult, tasks: readonly string[]) =>
    tasks.flatMap((id) => of(result, id));
  const gains = groups.map(({ name, tasks }) => {
    const [a, b] = [worth(runsOf(before, tasks)), worth(runsOf(after, tasks))];
    const range = worthRange(
      tasks.map((id) => of(before, id)),
      tasks.map((id) => of(after, id)),
    );
    const gain = a && b !== null ? `×${(b / a).toFixed(2)}` : "?";
    const spread = range ? `×${range[0].toFixed(2)} to ×${range[1].toFixed(2)}` : "?";
    return `| ${name.replace(", mean per run", "")} | ${show(a, 3)} → ${show(b, 3)} | ${gain} | ${spread} |`;
  });
  const tokens = (result: BenchmarkResult, kind: keyof BenchmarkTokens) =>
    mean(shared(result).map((run) => run.tokens?.[kind] ?? null));
  const kinds = ["input", "cacheRead", "cacheWrite", "output"] as const;

  return [
    `**${before.label}** → **${after.label}** (${after.provider}, ${after.model})`,
    "",
    "| Task | Passed | Cost (USD) | Model calls | Tool calls | Seconds |",
    "| --- | --- | --- | --- | --- | --- |",
    ...ids.map((id) => row(id, of(before, id), of(after, id))),
    ...groups.map(({ name, tasks }) => row(name, runsOf(before, tasks), runsOf(after, tasks))),
    "",
    "| V = passed / (USD × seconds) | Per run | Gain | 95% of redraws |",
    "| --- | --- | --- | --- |",
    ...gains,
    "",
    "| Tokens, mean per run | Uncached | Cache read | Cache write | Output |",
    "| --- | --- | --- | --- | --- |",
    `| | ${kinds.map((kind) => change(tokens(before, kind), tokens(after, kind), 0)).join(" | ")} |`,
    ...(notes.length > 0 ? ["", ...notes.map((note) => `- ${note}`)] : []),
  ].join("\n");
}
