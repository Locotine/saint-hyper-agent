import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { spawnSync } from "node:child_process";
import { test } from "node:test";

const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
const workflow = read("../workflows/ci.yml");
const setup = read("../actions/setup-workspace/action.yml");
const gate = workflow.match(
  /- name: Aggregate lane results[\s\S]*?        run: \|\n([\s\S]*?)(?=\n  [a-z_]+:|$)/,
)?.[1];
assert.ok(gate, "The actual aggregate shell must be covered, not a separate approximation");
const code = gate
  .split("\n")
  .map((line) => line.replace(/^          /, ""))
  .join("\n");
const lanes = ["TYPECHECK", "UNIT", "BROWSER", "BUILD", "WINDOWS_PROCESS", "MIGRATION_LINEAGE"];
const runGate = (overrides = {}) =>
  spawnSync("bash", ["-e", "-c", code], {
    encoding: "utf8",
    env: {
      ...process.env,
      CHANGES: "success",
      CODE: "true",
      STATIC_FAST: "success",
      ...Object.fromEntries(lanes.map((lane) => [lane, "success"])),
      ...overrides,
    },
  }).status;

test("full validation and deliberate docs-only skips pass the exact aggregate", () => {
  assert.equal(runGate(), 0);
  assert.equal(
    runGate({ CODE: "false", ...Object.fromEntries(lanes.map((lane) => [lane, "skipped"])) }),
    0,
  );
});
for (const lane of lanes) {
  test(`${lane}: failure, cancellation and unexpected skip cannot pass`, () => {
    for (const status of ["failure", "cancelled", "skipped", ""])
      assert.notEqual(runGate({ [lane]: status }), 0);
  });
}
test("planning failures, invalid output and static failures fail closed", () => {
  for (const status of ["failure", "cancelled", "skipped", ""]) {
    assert.notEqual(runGate({ CHANGES: status }), 0);
    assert.notEqual(runGate({ STATIC_FAST: status }), 0);
  }
  for (const value of ["", "undefined", "TRUE"]) assert.notEqual(runGate({ CODE: value }), 0);
});
test("docs-only cannot hide a failing or unexpectedly executed heavy lane", () => {
  const docs = { CODE: "false", ...Object.fromEntries(lanes.map((lane) => [lane, "skipped"])) };
  for (const lane of lanes)
    for (const status of ["success", "failure", "cancelled", ""])
      assert.notEqual(runGate({ ...docs, [lane]: status }), 0);
});
test("required check, independent static lane and full-history lineage stay intact", () => {
  assert.ok(workflow.includes("name: Format, Lint, Typecheck, Test, Browser Test, Build"));
  const staticJob = workflow.split("  static-fast:\n")[1].split("  static-typecheck:\n")[0];
  assert.ok(!staticJob.includes("needs:"));
  assert.ok(!workflow.includes("  release_smoke:"));
  assert.ok(workflow.includes("fetch-depth: 0"));
  assert.ok(workflow.includes("git tag --list 'v[0-9]*'"));
  assert.ok(!workflow.includes("continue-on-error"));
});
test("filtered scopes preserve lifecycle scripts and the scripts workspace links", () => {
  assert.ok(
    setup.includes("static) bun install --frozen-lockfile --filter './' --filter '@saint/scripts'"),
  );
  assert.ok(setup.includes("runtime) bun install --frozen-lockfile --concurrent-scripts=1"));
  assert.ok(!setup.includes("--ignore-scripts"));
  assert.ok(setup.includes("runner.os != 'Windows' && inputs.scope == 'full'"));
  assert.ok(setup.includes("steps.modules.outputs.cache-hit != 'true'"));
  assert.ok(setup.includes("inputs.turbo == 'true'"));
  const turbo = JSON.parse(read("../../turbo.json"));
  assert.equal(turbo.tasks.test.cache, false);
  assert.equal(turbo.tasks.typecheck.cache, false);
});
test("Windows install uses the runner-volume cache without changing other platforms", () => {
  const install = setup.match(
    /- name: Install dependencies[\s\S]*?      run: \|\n([\s\S]*?)(?=\n    - name:|\n*$)/,
  )?.[1];
  assert.ok(install);
  const command = install
    .split("\n")
    .map((line) => line.replace(/^        /, ""))
    .join("\n");
  for (const platform of ["Windows", "Linux", "macOS"]) {
    const result = spawnSync(
      "bash",
      [
        "-e",
        "-c",
        `bun() { printf 'cache=%s\\n' "$BUN_INSTALL_CACHE_DIR"; printf 'arg=%s\\n' "$@"; }\n${command}`,
      ],
      {
        encoding: "utf8",
        env: {
          ...process.env,
          RUNNER_OS: platform,
          RUNNER_TEMP: "/runner temp",
          WORKSPACE_SCOPE: "runtime",
          BUN_INSTALL_CACHE_DIR: "/existing-cache",
        },
      },
    );
    assert.equal(result.status, 0, result.stderr);
    assert.ok(result.stdout.includes("arg=--concurrent-scripts=1\n"), platform);
    const expectedCache =
      platform === "Windows" ? "/runner temp/bun-install-cache" : "/existing-cache";
    assert.ok(result.stdout.includes(`cache=${expectedCache}\n`), platform);
    assert.ok(
      result.stdout.includes("arg=install\narg=--frozen-lockfile\narg=--concurrent-scripts=1\n"),
      platform,
    );
  }
});
test("native Windows runtime and recovery tests are not replaced with Linux checks", () => {
  const windows = workflow.split("  windows_process:\n")[1].split("  migration_lineage:\n")[0];
  for (const token of [
    "src/windowsProcess.test.ts",
    "src/platformProcess.test.ts",
    "src/processRuntime.test.ts",
    "src/filesystemPlatform.test.ts",
    "src/platformEnvironment.test.ts",
    "src/migrationRecovery.test.ts",
    "cargo test --workspace",
  ])
    assert.ok(windows.includes(token), token);
});

test("Linux remote servers stay on the glibc baseline of the desktop packages", () => {
  const release = read("../workflows/release-tauri.yml");
  const servers = release.split("  build_remote_servers:\n")[1].split("  build_tauri:\n")[0];
  for (const [id, runner] of [
    ["linux-x64", "ubuntu-22.04"],
    ["linux-arm64", "ubuntu-22.04-arm"],
  ])
    assert.ok(servers.includes(`- id: ${id}\n            runner: ${runner}\n`), id);
  // Both jobs run the same check, the servers before their upload.
  assert.equal(release.split("scripts/check-max-glibc.sh").length - 1, 2);
  assert.ok(servers.indexOf("check-max-glibc.sh") < servers.indexOf("upload-artifact"));
  assert.ok(servers.includes("if: startsWith(matrix.id, 'linux-')"));
});

test("measured critical-path distribution stays three-way and skips redundant apt provisioning", () => {
  for (const shard of ["1/3", "2/3", "3/3"])
    assert.ok(workflow.includes(`shard: ${shard}`), `browser ${shard}`);
  for (const project of ["chat-follow", "chat-projects", "chat-workflows"])
    assert.ok(workflow.includes(`project: ${project}`), project);
  const browser = workflow.split("  browser:\n")[1].split("  build:\n")[0];
  assert.ok(browser.includes("./node_modules/.bin/playwright install chromium"));
  assert.ok(!browser.includes("playwright install --with-deps chromium"));
});
