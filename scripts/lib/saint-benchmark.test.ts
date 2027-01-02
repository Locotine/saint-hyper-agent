import fs from "node:fs";
import os from "node:os";
import path from "node:path";

import { afterAll, describe, expect, it } from "vitest";

import large from "../../benchmarks/fast-harness/tasks/large.json" with { type: "json" };
import suite from "../../benchmarks/fast-harness/tasks/suite.json" with { type: "json" };
import {
  type BenchmarkResult,
  type BenchmarkRun,
  type BenchmarkTask,
  checkTask,
  compareResults,
  editTaskFiles,
  prepareWorkspace,
  stepsOf,
  suiteHash,
  summarize,
  worth,
  writeTaskFiles,
} from "./saint-benchmark.ts";

const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "saint-benchmark-test-"));
afterAll(() => fs.rmSync(scratch, { recursive: true, force: true }));

const run = (task: string, extra: Partial<BenchmarkRun> = {}): BenchmarkRun => ({
  task,
  passed: true,
  costUsd: 0.02,
  modelCalls: 4,
  toolCalls: 3,
  seconds: 10,
  ...extra,
});
const result = (label: string, runs: BenchmarkRun[]): BenchmarkResult => ({
  label,
  serverVersion: "1",
  provider: "claudeAgent",
  model: "m",
  effort: null,
  fake: false,
  stoppedEarly: false,
  runs,
});

describe("the task suite", () => {
  it.each([...suite.tasks, ...large.tasks] as unknown as BenchmarkTask[])(
    "$id fails untouched and passes when solved",
    async (task) => {
      const root = path.join(scratch, task.id);
      prepareWorkspace(task, root);
      for (const step of stepsOf(task)) {
        expect(await checkTask(step, root, "")).not.toBeNull();
        editTaskFiles(root, step.solution.edits);
        writeTaskFiles(root, step.solution.files ?? {});
        expect(await checkTask(step, root, step.solution.reply ?? "")).toBeNull();
      }
    },
    120_000,
  );

  it("notices a changed task", () => {
    const tasks = suite.tasks as unknown as BenchmarkTask[];
    // The tasks are locked: a changed one makes every earlier result useless.
    expect(suiteHash(tasks)).toBe("833065582204eb2f");
    expect(suiteHash(tasks.slice(1))).not.toBe(suiteHash(tasks));
  });
});

describe("summarize", () => {
  it("keeps an unknown cost unknown", () => {
    const summary = summarize([run("a"), run("a", { passed: false, costUsd: null })]);
    expect(summary).toMatchObject({ runs: 2, passed: 1, costUsd: null, modelCalls: 4 });
  });
});

describe("worth", () => {
  it("counts passed work per dollar and second, and fails with the cost", () => {
    expect(worth([run("a"), run("a", { passed: false })])).toBeCloseTo(0.5 / (0.02 * 10));
    expect(worth([run("a", { costUsd: null })])).toBeNull();
  });
});

describe("compareResults", () => {
  it("shows both values and the change for shared tasks", () => {
    const table = compareResults(
      result("old", [run("a"), run("gone")]),
      result("new", [run("a", { costUsd: 0.01, passed: false })]),
    );
    expect(table).toContain("| a | 1/1 → 0/1 | 0.0200 → 0.0100 (-50%) |");
    expect(table).not.toContain("| gone |");
    expect(table).toContain("1 task(s) ran in only one");
    expect(table).toContain("small differences are chance");
  });

  it("multiplies the gains of cost and time, and shows held-out tasks apart", () => {
    const table = compareResults(
      result("old", [run("a"), run("h", { heldOut: true })]),
      result("new", [
        run("a", { costUsd: 0.01, seconds: 5 }),
        run("h", { heldOut: true, costUsd: 0.01 }),
      ]),
    );
    expect(table).toContain("| Tuned on | 5.000 → 20.000 | ×4.00 | ×4.00 to ×4.00 |");
    expect(table).toContain("| Held out | 5.000 → 10.000 | ×2.00 | ×2.00 to ×2.00 |");
  });

  it("says when two results used different models", () => {
    const table = compareResults(result("old", [run("a")]), {
      ...result("new", [run("a")]),
      model: "other",
    });
    expect(table).toContain("Not comparable: model is m and other.");
  });
});
