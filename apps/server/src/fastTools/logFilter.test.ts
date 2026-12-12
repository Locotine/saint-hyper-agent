import { describe, expect, it } from "vitest";

import {
  collapseRepeatedLines,
  detectCheckLogRunner,
  filterCheckLog,
  simulateCarriageReturns,
  stripAnsi,
} from "./logFilter.ts";

describe("fastTools/logFilter", () => {
  it("strips ANSI color and cursor sequences", () => {
    const colored = "\u001b[31mFAIL\u001b[39m src/foo.test.ts \u001b[2m(12ms)\u001b[22m";
    expect(stripAnsi(colored)).toBe("FAIL src/foo.test.ts (12ms)");
  });

  it("auto-detects wrapped package script runners from output signatures", () => {
    expect(
      detectCheckLogRunner(
        "bun",
        ["run", "test"],
        " Test Files  2 passed (2)\n      Tests  40 passed (40)\n",
      ),
    ).toBe("vitest");
    expect(
      detectCheckLogRunner(
        "bun",
        ["run", "typecheck"],
        "src/app.ts(12,5): error TS2322: Type 'string' is not assignable to type 'number'.\n",
      ),
    ).toBe("tsc");
    expect(detectCheckLogRunner("bun", ["run", "lint"], "Found 0 warnings and 2 errors.\n")).toBe(
      "oxlint",
    );
    expect(
      detectCheckLogRunner("cargo", ["test"], "test result: ok. 95 passed; 0 failed; 0 ignored;\n"),
    ).toBe("cargo");
  });

  it("compresses noisy passing vitest logs by >90% while preserving summary", () => {
    const passingLines = Array.from(
      { length: 200 },
      (_, idx) =>
        `\u001b[32m ✓ \u001b[39msrc/suite-${idx}.test.ts (15 tests) 42ms\nstdout | applying migration 00${idx}_init.sql ... done`,
    ).join("\n");
    const stdout = [
      " RUN  v4.0.0 F:/repo",
      passingLines,
      " Test Files  200 passed (200)",
      "      Tests  3000 passed (3000)",
      "   Duration  4.12s",
    ].join("\n");

    const res = filterCheckLog({
      command: "bunx",
      args: ["vitest", "run"],
      stdout,
      stderr: "",
      exitCode: 0,
    });

    expect(res.ok).toBe(true);
    expect(res.runner).toBe("vitest");
    expect(res.failures).toEqual([]);
    expect(res.summary).toContain("Test Files 200 passed (200)");
    expect(res.summary).toContain("Tests 3000 passed (3000)");
    expect(res.reductionPct).toBeGreaterThan(95);
  });

  it("extracts structured vitest failures and drops passing/node_modules noise", () => {
    const noise = Array.from(
      { length: 120 },
      (_, i) => ` ✓ src/ok-${i}.test.ts (5 tests) 10ms\nstdout | sqlite seed row ${i}`,
    ).join("\n");
    const stdout = [
      noise,
      "⎯⎯⎯⎯⎯⎯⎯ Failed Tests 1 ⎯⎯⎯⎯⎯⎯⎯",
      " \u001b[31mFAIL\u001b[39m  src/math.test.ts > add > sums positive numbers",
      "AssertionError: expected 5 to be 4",
      "- Expected: 4",
      "+ Received: 5",
      " ❯ src/math.test.ts:14:20",
      " ❯ node_modules/vitest/dist/runner.js:99:12",
      "⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯",
      " Test Files  1 failed | 120 passed (121)",
      "      Tests  1 failed | 600 passed (601)",
    ].join("\n");

    const res = filterCheckLog({
      command: "bun",
      args: ["run", "test"],
      stdout,
      stderr: "",
      exitCode: 1,
    });

    expect(res.ok).toBe(false);
    expect(res.runner).toBe("vitest");
    expect(res.totalFailures).toBe(1);
    expect(res.failures[0]).toMatchObject({
      title: "src/math.test.ts > add > sums positive numbers",
      location: "src/math.test.ts:14:20",
    });
    expect(res.failures[0]!.detail.join("\n")).toContain("AssertionError: expected 5 to be 4");
    expect(res.failures[0]!.detail.join("\n")).not.toContain("node_modules");
    expect(res.reductionPct).toBeGreaterThan(85);
  });

  it("extracts tsc/tsgo errors with locations and continuation details", () => {
    const stdout = [
      "apps/server/src/a.ts(10,3): error TS2322: Type 'string' is not assignable to type 'number'.",
      "apps/server/src/b.ts:22:14 - error TS2345: Argument of type 'Foo' is not assignable to parameter of type 'Bar'.",
      "  Property 'id' is missing in type 'Foo' but required in type 'Bar'.",
      "apps/server/src/c.ts(5,1): warning TS6133: 'unused' is declared but its value is never read.",
    ].join("\n");

    const res = filterCheckLog({
      command: "bun",
      args: ["run", "typecheck"],
      stdout,
      stderr: "",
      exitCode: 2,
    });

    expect(res.ok).toBe(false);
    expect(res.runner).toBe("tsc");
    expect(res.totalFailures).toBe(2);
    expect(res.summary).toBe("tsc: 2 error(s) across 2 file(s), 1 warning(s)");
    expect(res.failures[0]).toEqual({
      title: "TS2322: Type 'string' is not assignable to type 'number'.",
      location: "apps/server/src/a.ts:10:3",
      detail: [],
    });
    expect(res.failures[1]).toEqual({
      title: "TS2345: Argument of type 'Foo' is not assignable to parameter of type 'Bar'.",
      location: "apps/server/src/b.ts:22:14",
      detail: ["Property 'id' is missing in type 'Foo' but required in type 'Bar'."],
    });
  });

  it("extracts cargo compiler errors and failed tests while dropping compile progress walls", () => {
    const compiling = Array.from(
      { length: 80 },
      (_, i) => `   Compiling dep_crate_${i} v0.1.${i}`,
    ).join("\n");
    const stderr = [
      compiling,
      "warning: unused variable: `tmp`",
      "error[E0308]: mismatched types",
      "  --> src/fast_tools/read.rs:42:12",
      "   |",
      '42 |     return "nope";',
      "   |            ^^^^^^ expected `usize`, found `&str`",
      "",
      'error: could not compile `saint-desktop` (bin "saint-desktop") due to 1 previous error',
    ].join("\n");

    const res = filterCheckLog({
      command: "cargo",
      args: ["check"],
      stdout: "",
      stderr,
      exitCode: 101,
    });

    expect(res.ok).toBe(false);
    expect(res.runner).toBe("cargo");
    expect(res.totalFailures).toBe(1);
    expect(res.failures[0]).toMatchObject({
      title: "error[E0308]: mismatched types",
      location: "src/fast_tools/read.rs:42:12",
    });
    expect(res.summary).toContain("1 warning(s)");
    expect(res.reductionPct).toBeGreaterThan(80);
  });

  it("extracts cargo test failure stdout blocks", () => {
    const stdout = [
      "running 3 tests",
      "test fast_tools::read::ok_one ... ok",
      "test fast_tools::read::ok_two ... ok",
      "test fast_tools::patch::stale_check ... FAILED",
      "",
      "failures:",
      "",
      "---- fast_tools::patch::stale_check stdout ----",
      "thread 'fast_tools::patch::stale_check' panicked at src/fast_tools/patch.rs:88:9:",
      "assertion `left == right` failed",
      "  left: 1",
      " right: 2",
      "",
      "test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out",
    ].join("\n");

    const res = filterCheckLog({
      command: "cargo",
      args: ["test"],
      stdout,
      stderr: "",
      exitCode: 101,
    });

    expect(res.ok).toBe(false);
    expect(res.runner).toBe("cargo");
    expect(res.totalFailures).toBe(1);
    expect(res.failures[0]).toMatchObject({
      title: "test fast_tools::patch::stale_check FAILED",
      location: "src/fast_tools/patch.rs:88:9",
    });
    expect(res.summary).toContain("test result: FAILED. 2 passed; 1 failed");
  });

  it("extracts oxlint errors and ignores warning blocks", () => {
    const stdout = [
      "  ! eslint(no-console): Unexpected console statement.",
      "   ╭─[apps/server/src/warn.ts:3:1]",
      "   ╰────",
      "",
      "  × typescript-eslint(no-floating-promises): Promises must be awaited.",
      "   ╭─[apps/server/src/bad.ts:18:5]",
      " 18 │     doAsyncThing();",
      "   ╰────",
      "  help: Add `await` or handle the returned promise.",
      "",
      "Found 1 warning and 1 error.",
    ].join("\n");

    const res = filterCheckLog({
      command: "bun",
      args: ["run", "lint"],
      stdout,
      stderr: "",
      exitCode: 1,
    });

    expect(res.ok).toBe(false);
    expect(res.runner).toBe("oxlint");
    expect(res.summary).toBe("Found 1 warning and 1 error.");
    expect(res.totalFailures).toBe(1);
    expect(res.failures[0]).toMatchObject({
      title: "typescript-eslint(no-floating-promises): Promises must be awaited.",
      location: "apps/server/src/bad.ts:18:5",
    });
  });

  it("caps failures and marks timeouts clearly", () => {
    const errors = Array.from(
      { length: 12 },
      (_, i) => `src/f${i}.ts(1,1): error TS2304: Cannot find name 'x${i}'.`,
    ).join("\n");

    const res = filterCheckLog({
      command: "tsc",
      args: ["--noEmit"],
      stdout: errors,
      stderr: "",
      exitCode: null,
      timedOut: true,
      maxFailures: 5,
    });

    expect(res.ok).toBe(false);
    expect(res.timedOut).toBe(true);
    expect(res.summary.startsWith("timed out:")).toBe(true);
    expect(res.totalFailures).toBe(12);
    expect(res.failures).toHaveLength(5);
    expect(res.truncatedFailures).toBe(true);
  });

  it("simulates carriage-return progress overwrites and collapses repeated log lines", () => {
    expect(
      simulateCarriageReturns("Downloading 10%\rDownloading 50%\rDownloading 100%\nDone"),
    ).toBe("Downloading 100%\nDone");
    expect(collapseRepeatedLines("warn: retry\nwarn: retry\nwarn: retry\nok")).toBe(
      "warn: retry [repeated ×3]\nok",
    );
  });

  it("detects and extracts failures from node --test TAP/spec output", () => {
    const stdout = [
      "✔ adds two numbers (1.2ms)",
      "✖ multiplies negative numbers (2.1ms)",
      "  AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:",
      "  -6 !== 6",
      "      at TestContext.<anonymous> (src/math.test.mjs:18:10)",
      "      at node:internal/test_runner/test:900:12",
      "ℹ tests 20",
      "ℹ pass 19",
      "ℹ fail 1",
    ].join("\n");

    expect(detectCheckLogRunner("node", ["--test"], stdout)).toBe("node-test");
    const res = filterCheckLog({
      command: "node",
      args: ["--test"],
      stdout,
      stderr: "",
      exitCode: 1,
    });
    expect(res.ok).toBe(false);
    expect(res.runner).toBe("node-test");
    expect(res.totalFailures).toBe(1);
    expect(res.failures[0]).toMatchObject({
      title: "multiplies negative numbers (2.1ms)",
      location: "src/math.test.mjs:18:10",
    });
    expect(res.summary).toContain("tests 20");
    expect(res.summary).toContain("fail 1");
  });
});
