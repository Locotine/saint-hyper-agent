import fs from "node:fs";
import os from "node:os";
import path from "node:path";

import { afterAll, describe, expect, it } from "vitest";

import suite from "../../benchmarks/fast-harness/tasks/suite.json" with { type: "json" };
import {
  type BenchmarkResult,
  type BenchmarkRun,
  type BenchmarkTask,
  checkTask,
  compareResults,
  summarize,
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
  it.each(suite.tasks as unknown as BenchmarkTask[])(
    "$id fails untouched and passes when solved",
    async (task) => {
      const root = path.join(scratch, task.id);
      writeTaskFiles(root, task.files);
      expect(await checkTask(task, root, "")).not.toBeNull();
      writeTaskFiles(root, task.solution.files ?? {});
      expect(await checkTask(task, root, task.solution.reply ?? "")).toBeNull();
    },
  );
});

describe("summarize", () => {
  it("keeps an unknown cost unknown", () => {
    const summary = summarize([run("a"), run("a", { passed: false, costUsd: null })]);
    expect(summary).toMatchObject({ runs: 2, passed: 1, costUsd: null, modelCalls: 4 });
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

  it("says when two results used different models", () => {
    const table = compareResults(result("old", [run("a")]), {
      ...result("new", [run("a")]),
      model: "other",
    });
    expect(table).toContain("Not comparable: model is m and other.");
  });
});
