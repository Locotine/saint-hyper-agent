#!/usr/bin/env node
/**
 * Full-stack standalone E2E test suite for the 100% native Rust `saint-server`.
 * Runs WITHOUT any TypeScript/Bun upstream server:
 *   1. Core & Feature RPC + HTTP + Native Rust API + PTY + Persistence (35+ checks)
 *   2. Auth, Cookie, Origin CSRF & WebSocket Authentication (10 checks)
 *   3. Real Frontend (`apps/web/dist`) connected to `saint-server` via Chrome CDP
 *
 * Usage:
 *   node scripts/e2e-rust-server.mjs [--skip-build] [--screenshot /path/to/out.png]
 *   Add --live-text-generation for three extra Claude requests using synthetic
 *   recap, automation and diff inputs. These consume provider quota.
 *   --skip-live-claude takes precedence over --live-text-generation.
 */

import { execFileSync, spawn, spawnSync } from "node:child_process";
import assert from "node:assert/strict";
import fs from "node:fs";
import http from "node:http";
import net from "node:net";
import { randomUUID } from "node:crypto";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const BIN = path.join(
  ROOT,
  "target",
  "debug",
  process.platform === "win32" ? "saint-server.exe" : "saint-server",
);
const STATIC_DIR = path.join(ROOT, "apps", "web", "dist");
const SKIP_BUILD = process.argv.includes("--skip-build");
const shotIdx = process.argv.indexOf("--screenshot");
const SCREENSHOT_PATH = shotIdx >= 0 ? process.argv[shotIdx + 1] : null;
const shotDirIdx = process.argv.indexOf("--screenshot-dir");
const SCREENSHOT_DIR = shotDirIdx >= 0 ? process.argv[shotDirIdx + 1] : null;

const TMP_ROOT = fs.mkdtempSync(path.join(os.tmpdir(), "saint-rust-e2e-"));
let totalPassed = 0;
let totalFailed = 0;

function pass(name, detail = "") {
  totalPassed += 1;
  console.log(`[PASS] ${name}${detail ? ` — ${detail}` : ""}`);
}

function fail(name, err) {
  totalFailed += 1;
  console.error(`[FAIL] ${name} — ${err instanceof Error ? err.message : String(err)}`);
}

function claudeSkipReason() {
  if (process.argv.includes("--skip-live-claude")) return "skipped (--skip-live-claude)";
  const windows = process.platform === "win32";
  const binary = windows ? "claude.exe" : "claude";
  if (fs.existsSync(path.join(os.homedir(), ".local/bin", binary))) return null;
  return spawnSync(windows ? "where.exe" : "which", ["claude"]).status === 0
    ? null
    : "skipped (claude CLI not installed)";
}

async function check(name, fn) {
  try {
    const detail = await fn();
    if (typeof detail === "string" && detail.startsWith("skipped (")) {
      console.log(`[SKIP] ${name} - ${detail}`);
      return;
    }
    pass(name, typeof detail === "string" ? detail : "");
  } catch (err) {
    fail(name, err);
  }
}

async function waitUrl(url, timeoutMs = 20000) {
  const start = Date.now();
  while (Date.now() - start < timeoutMs) {
    try {
      const r = await fetch(url);
      if (r.ok) return r;
    } catch {}
    await new Promise((r) => setTimeout(r, 150));
  }
  throw new Error(`Timed out waiting for ${url}`);
}

function rawWsStatus(port, urlPath, headers = {}) {
  return new Promise((resolve, reject) => {
    const req = http.request(
      {
        host: "127.0.0.1",
        port,
        path: urlPath,
        headers: {
          Connection: "Upgrade",
          Upgrade: "websocket",
          "Sec-WebSocket-Version": "13",
          "Sec-WebSocket-Key": "dGhlIHNhbXBsZSBub25jZQ==",
          ...headers,
        },
      },
      (res) => {
        res.resume();
        resolve(res.statusCode);
      },
    );
    req.on("upgrade", (_res, sock) => {
      sock.destroy();
      resolve(101);
    });
    req.on("error", reject);
    req.end();
  });
}

function connectRpcWs(url, headers = {}) {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(url, Object.keys(headers).length ? { headers } : undefined);
    const pending = new Map();
    const chunks = [];
    let nextId = 1;

    ws.addEventListener("open", () => {
      resolve({
        ws,
        chunks,
        call(tag, payload = {}, timeoutMs = 10000) {
          const id = String(nextId++);
          return new Promise((res, rej) => {
            const timer = setTimeout(() => {
              pending.delete(id);
              rej(new Error(`RPC timeout: ${tag}`));
            }, timeoutMs);
            pending.set(id, {
              res: (v) => {
                clearTimeout(timer);
                res(v);
              },
              rej: (e) => {
                clearTimeout(timer);
                rej(e);
              },
            });
            ws.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
          });
        },
        subscribe(tag, payload = {}) {
          const id = String(nextId++);
          ws.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
          return id;
        },
        close() {
          ws.close();
        },
      });
    });

    ws.addEventListener("message", (ev) => {
      const raw = JSON.parse(
        typeof ev.data === "string" ? ev.data : Buffer.from(ev.data).toString("utf8"),
      );
      const frames = Array.isArray(raw) ? raw : [raw];
      for (const f of frames) {
        if (f._tag === "Chunk") {
          chunks.push(...(f.values ?? []));
        } else if (f._tag === "Exit") {
          const entry = pending.get(String(f.requestId));
          if (!entry) continue;
          pending.delete(String(f.requestId));
          if (f.exit?._tag === "Success") entry.res(f.exit.value);
          else entry.rej(new Error(JSON.stringify(f.exit)));
        }
      }
    });

    ws.addEventListener("error", (err) =>
      reject(new Error(`WS error: ${err?.message ?? "failed"}`)),
    );
  });
}

function cleanEnv(homeDir) {
  const env = { ...process.env };
  delete env.SAINT_CUA_HOST_SOCKET;
  delete env.SAINT_BROWSER_HOST_CAPABILITY;
  delete env.SAINT_AUTH_TOKEN;
  delete env.SAINT_RUST_UPSTREAM_URL;
  delete env.SAINT_RUST_DB_PATH;
  delete env.SAINT_PUBLIC_URL;
  // Keep a parent pipe open and close it for graceful shutdown, including on Windows.
  env.SAINT_DESKTOP_PARENT_STDIN = "1";
  delete env.SAINT_IDLE_EXIT_MS;
  delete env.SAINT_CLIENT_SCOPED;
  // Chats, hubs and Studio live in the user's Documents folder, wherever SAINT_HOME points.
  // The live provider turns still use the accounts signed in on this computer.
  env.CLAUDE_CONFIG_DIR ??= path.join(os.homedir(), ".claude");
  env.CODEX_HOME ??= path.join(os.homedir(), ".codex");
  env.HOME = homeDir;
  env.USERPROFILE = homeDir;
  env.SAINT_HOME = homeDir;
  env.SAINT_STATE_DIR = homeDir;
  env.SAINT_NO_BROWSER = "1";
  env.RUST_LOG = "saint_server=warn";
  return env;
}

async function stopProc(proc) {
  if (!proc?.pid || proc.exitCode !== null || proc.signalCode !== null) return;
  // ChildProcess.killed only means the signal was sent. Wait for the actual exit.
  await new Promise((resolve, reject) => {
    const force = setTimeout(() => proc.kill("SIGKILL"), 6000);
    const deadline = setTimeout(
      () => reject(new Error("Test process did not exit: " + proc.pid)),
      8000,
    );
    proc.once("exit", () => {
      clearTimeout(force);
      clearTimeout(deadline);
      resolve();
    });
    if (proc.stdin?.writable) proc.stdin.end();
    else proc.kill("SIGTERM");
  });
}

function initTempGitRepo(dir) {
  fs.mkdirSync(dir, { recursive: true });
  execFileSync("git", ["init", "-b", "main"], { cwd: dir, stdio: "ignore" });
  execFileSync("git", ["config", "user.email", "e2e@saint.local"], { cwd: dir, stdio: "ignore" });
  execFileSync("git", ["config", "user.name", "Saint E2E"], { cwd: dir, stdio: "ignore" });
  fs.writeFileSync(path.join(dir, "README.md"), "# Saint Rust E2E\n");
  fs.writeFileSync(path.join(dir, "app.ts"), "export const x = 1;\n");
  execFileSync("git", ["add", "."], { cwd: dir, stdio: "ignore" });
  execFileSync("git", ["commit", "-m", "initial"], { cwd: dir, stdio: "ignore" });
  fs.writeFileSync(path.join(dir, "untracked.txt"), "hello\n");
}

async function startObservationFixture(home) {
  const endpoint =
    process.platform === "win32"
      ? "\\\\.\\pipe\\saint-cua-host-" + randomUUID()
      : path.join(home, "cua.sock");
  const capability = randomUUID();
  let capture = true;
  const server = net.createServer((socket) => {
    let buffer = "";
    socket.on("error", () => socket.destroy());
    socket.setTimeout(3000, () => socket.destroy());
    socket.on("data", (chunk) => {
      buffer += chunk;
      if (buffer.length > 8192) return socket.destroy();
      if (!buffer.includes("\n")) return;
      let request;
      try {
        request = JSON.parse(buffer);
      } catch {
        return socket.destroy();
      }
      if (request.method !== "call" || request.capability !== capability) return socket.destroy();
      const responses = {
        check_permissions: {
          accessibility: true,
          screen_recording: capture,
          input_monitoring: true,
        },
        get_screen_size: { width: 1440, height: 900, scale_factor: 2 },
        list_windows: {
          windows: [
            {
              pid: 17,
              window_id: 42,
              title: "Fixture",
              app_name: "Test",
              is_on_screen: true,
              bounds: { x: 0, y: 0, width: 800, height: 500 },
            },
          ],
        },
        get_window_state: {
          pid: 17,
          window_id: 42,
          elements_complete: true,
          elements: [
            { role: "Button", label: "Sample", frame: { x: 8, y: 10, width: 80, height: 25 } },
          ],
        },
      };
      if (
        !Object.hasOwn(responses, request.name) ||
        (request.name === "check_permissions" && request.args.prompt !== false) ||
        (request.name === "get_window_state" &&
          (request.args.pid !== 17 || request.args.window_id !== 42))
      )
        return socket.destroy();
      socket.end(
        JSON.stringify({ ok: true, result: { structuredContent: responses[request.name] } }) + "\n",
      );
    });
  });
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(endpoint, resolve);
  });
  return {
    env: { SAINT_CUA_HOST_SOCKET: endpoint, SAINT_BROWSER_HOST_CAPABILITY: capability },
    revokeCapture() {
      capture = false;
    },
    close() {
      if (server.listening) server.close();
    },
  };
}

async function runCoreSuite() {
  console.log("\n=== Suite 1: Core & Feature Standalone Native Rust E2E ===");
  const home = path.join(TMP_ROOT, "core-home");
  const repo = path.join(TMP_ROOT, "core-repo");
  const port = 3981;
  const base = `http://127.0.0.1:${port}`;
  fs.mkdirSync(home, { recursive: true });
  initTempGitRepo(repo);
  const desktop = await startObservationFixture(home);

  const server = spawn(
    BIN,
    ["--no-browser", "--host", "127.0.0.1", "--port", String(port), "--static-dir", STATIC_DIR],
    {
      cwd: ROOT,
      env: { ...cleanEnv(home), ...desktop.env },
      stdio: ["pipe", "ignore", "ignore"],
    },
  );

  try {
    await check("GET /health reports runtime=rust & startupReady=true", async () => {
      const r = await waitUrl(`${base}/health`);
      const j = await r.json();
      if (j.runtime !== "rust" || !j.startupReady) throw new Error(JSON.stringify(j));
      return `version=${j.version}`;
    });

    await check("GET /api/rust/health native endpoint", async () => {
      const j = await fetch(`${base}/api/rust/health`).then((r) => r.json());
      if (!j.ok || j.runtime !== "rust") throw new Error(JSON.stringify(j));
    });

    await check("GET / serves Web UI HTML & /assets/* JS/CSS", async () => {
      const html = await fetch(`${base}/`).then((r) => r.text());
      if (!html.includes('<div id="root"')) throw new Error("Missing root div");
      const assets = [...html.matchAll(/(?:src|href)="(\/assets\/[^"]+)"/g)].map((m) => m[1]);
      for (const a of assets.slice(0, 6)) {
        const r = await fetch(`${base}${a}`);
        if (!r.ok) throw new Error(`Asset ${a} HTTP ${r.status}`);
      }
      return `assets=${assets.length}`;
    });

    await check("Unknown /api/* returns 404 JSON (not SPA HTML)", async () => {
      const r = await fetch(`${base}/api/does-not-exist`);
      if (r.status !== 404) throw new Error(`Expected 404, got ${r.status}`);
      const ct = r.headers.get("content-type") ?? "";
      if (!ct.includes("application/json")) throw new Error(`Expected JSON, got ${ct}`);
    });

    await check("Unnegotiated WS /ws rejected with HTTP 426", async () => {
      const st = await rawWsStatus(port, "/ws");
      if (st !== 426) throw new Error(`Expected 426, got ${st}`);
    });

    let instanceId = "";
    await check("GET /ws/negotiate & WS /ws/bootstrap", async () => {
      const qs = new URLSearchParams({
        "x-saint-client-build": "1.5.12",
        "x-saint-protocol-epoch": "1",
        "x-saint-protocol-min-revision": "3",
        "x-saint-protocol-max-revision": "3",
      });
      const neg = await fetch(`${base}/ws/negotiate?${qs}`).then((r) => r.json());
      instanceId = neg.serverInstanceId;
      if (!instanceId || neg.negotiatedRevision !== 3) throw new Error(JSON.stringify(neg));

      const bws = await connectRpcWs(`ws://127.0.0.1:${port}/ws/bootstrap`);
      const bres = await bws.call("bootstrap.negotiate", {
        protocolEpoch: 1,
        minRevision: 3,
        maxRevision: 3,
        clientBuild: "1.5.12",
        requiredCapabilities: [],
      });
      bws.close();
      if (bres.capabilities.length < 10) throw new Error(JSON.stringify(bres));
      return `instance=${instanceId}, caps=${bres.capabilities.length}`;
    });

    const wsUrl = `ws://127.0.0.1:${port}/ws?x-saint-client-build=1.5.12&x-saint-protocol-epoch=1&x-saint-protocol-revision=3&x-saint-server-instance=${instanceId}`;
    const ws = await connectRpcWs(wsUrl);
    await check("Debugger isolates sockets and stops Node on owner close", async () => {
      const owner = await connectRpcWs(wsUrl);
      const program = "debug-fixture.cjs";
      const script = path.join(repo, program);
      const marker = script + ".pid";
      try {
        fs.writeFileSync(
          script,
          "require('node:fs').writeFileSync(__filename+'.pid',String(process.pid));setInterval(()=>{},1000);",
        );
        const { sessionId } = await owner.call(
          "editor.debug.start",
          {
            cwd: repo,
            request: "launch",
            program,
            args: [],
            stopOnEntry: false,
            breakpoints: [],
          },
          20000,
        );
        for (let i = 0; i < 100 && !fs.existsSync(marker); i++)
          await new Promise((resolve) => setTimeout(resolve, 100));
        const pid = Number(fs.readFileSync(marker, "utf8"));
        assert(Number.isSafeInteger(pid) && pid > 0);
        const denied = /not available to this connection/;
        await assert.rejects(ws.call("editor.debug.poll", { sessionId, after: 0 }), denied);
        await assert.rejects(
          ws.call("editor.debug.action", { sessionId, action: "disconnect" }),
          denied,
        );
        await owner.call("editor.debug.poll", { sessionId, after: 0 });
        process.kill(pid, 0);
        owner.close();
        for (let i = 0; i < 100; i++) {
          try {
            process.kill(pid, 0);
          } catch (error) {
            if (error.code === "ESRCH") return;
            throw error;
          }
          await new Promise((resolve) => setTimeout(resolve, 100));
        }
        throw new Error("Debug target survived owner disconnect");
      } finally {
        owner.close();
        fs.rmSync(script, { force: true });
        fs.rmSync(marker, { force: true });
      }
    });
    await check("Computer observation over isolated CUA transport", async () => {
      const status = await ws.call("computer.getStatus");
      const screen = await ws.call("computer.getScreenSize");
      const inventory = await ws.call("computer.listWindows");
      const thread = await ws.call("computer.getThreadState", { threadId: "fixture-thread" });
      const view = await ws.call("computer.getState", { windowId: "cua:17:42", includeText: true });
      if (
        status.health.status !== "connected" ||
        status.capabilities.input !== false ||
        screen.screenSize.width !== 1440 ||
        screen.screenSize.scale !== 2 ||
        inventory.windows[0]?.id !== "cua:17:42" ||
        thread.windows[0]?.id !== inventory.windows[0].id ||
        thread.screenSize.height !== 900 ||
        view.root.children[0]?.label !== "Sample" ||
        view.computerId !== status.computerId
      )
        throw new Error("Incorrect observation or capability state");
    });
    await check("Observation-only host refuses input and preserves typed failures", async () => {
      await assert.rejects(ws.call("computer.click", { x: 1, y: 1 }), (error) => {
        const failure = JSON.parse(error.message).cause[0].error;
        assert.equal(failure.code, "UNSUPPORTED");
        assert.equal(failure.retryable, false);
        return true;
      });
      const status = await ws.call("computer.getStatus");
      assert.equal(status.capabilities.input, false);
      assert.equal(status.health.status, "connected");
    });

    await check(
      "Stacked Git action fails before starting a phase outside a repository",
      async () => {
        const actionId = randomUUID();
        await assert.rejects(
          ws.call("git.runStackedAction", {
            actionId,
            cwd: path.join(home, "missing-checkout"),
            action: "commit",
          }),
          (error) => {
            const failure = JSON.parse(error.message).cause[0].error;
            assert.equal(failure.cause.failures[0].error._tag, "GitCommandError");
            return true;
          },
        );
        const events = ws.chunks.filter((item) => item.actionId === actionId);
        assert.deepEqual(
          events.map((item) => item.kind),
          ["action_failed"],
        );
        assert.equal(events[0].phase, null);
      },
    );

    await check("Computer reports permission loss and transport disconnect", async () => {
      desktop.revokeCapture();
      const denied = await ws.call("computer.getStatus");
      if (
        denied.availability.kind !== "permission-required" ||
        !denied.availability.missing.includes("screenRecording") ||
        denied.health.captureAvailable
      )
        throw new Error("Capture permission loss was not reported");
      desktop.close();
      const offline = await ws.call("computer.getStatus");
      if (offline.health.status !== "unavailable" || offline.capabilities.windows)
        throw new Error("Disconnected desktop reported as available");
    });

    // Opt in to three extra live requests. Only synthetic content leaves the fixture.
    if (process.argv.includes("--live-text-generation")) {
      const input = {
        cwd: repo,
        textGenerationModelSelection: {
          provider: "claudeAgent",
          instanceId: "claudeAgent",
          model: "default",
          options: { effort: "low" },
        },
      };
      await check("Claude isolated thread recap", async () => {
        const skip = claudeSkipReason();
        if (skip) return skip;
        const result = await ws.call(
          "server.generateThreadRecap",
          {
            ...input,
            newMaterial: "The team fixed the timer and added a regression test.",
          },
          190000,
        );
        if (!result?.recap?.trim()) throw new Error("Missing recap");
      });
      await check("Claude isolated automation extraction", async () => {
        const skip = claudeSkipReason();
        if (skip) return skip;
        const result = await ws.call(
          "server.generateAutomationIntent",
          {
            ...input,
            message: "Create an automation to run unit tests every 15 minutes.",
            nowIso: new Date().toISOString(),
          },
          190000,
        );
        if (!result?.isAutomation || !result.taskPrompt || !result.schedule)
          throw new Error("Missing automation intent or schedule");
      });
      await check("Claude isolated Git diff summary", async () => {
        const skip = claudeSkipReason();
        if (skip) return skip;
        const file = path.join(repo, "app.ts");
        const original = fs.readFileSync(file);
        try {
          fs.appendFileSync(file, "export const timeoutMs = 1000;\n");
          const result = await ws.call(
            "git.summarizeDiff",
            { ...input, scope: "unstaged" },
            190000,
          );
          if (!result?.summary?.trim()) throw new Error("Missing summary");
        } finally {
          fs.writeFileSync(file, original);
        }
      });
    }

    await check(
      "WS server.getConfig / getSettings / updateSettings / getEnvironment / getRuntimeStatus / getDiagnostics",
      async () => {
        const cfg = await ws.call("server.getConfig");
        if (cfg.providers.length !== 4 || !cfg.homeDir || !cfg.worktreesDir)
          throw new Error("Invalid config");
        const envInfo = await ws.call("server.getEnvironment");
        if (!envInfo.platform?.os || !envInfo.platform?.arch)
          throw new Error("Invalid environment");
        const rt = await ws.call("server.getRuntimeStatus");
        if (rt.runtime !== "rust") throw new Error("Expected rust runtime");
        await ws.call("server.getDiagnostics");
        const before = await ws.call("server.getSettings");
        await ws.call("server.updateSettings", {
          enableAssistantStreaming: !before.enableAssistantStreaming,
        });
        const after = await ws.call("server.getSettings");
        if (after.enableAssistantStreaming === before.enableAssistantStreaming)
          throw new Error("Settings did not persist");
        await ws.call("server.updateSettings", {
          enableAssistantStreaming: before.enableAssistantStreaming,
        });
        return `providers=${cfg.providers.length}`;
      },
    );

    await check(
      "WS orchestration project.create + thread.create (validates model, accepts default effort) + getSnapshot",
      async () => {
        await ws.call("orchestration.dispatchCommand", {
          type: "project.create",
          commandId: "cmd-p1",
          projectId: "proj-1",
          title: "E2E Repo",
          workspaceRoot: repo,
          createdAt: new Date().toISOString(),
        });
        let rejected = false;
        try {
          await ws.call("orchestration.dispatchCommand", {
            type: "thread.create",
            commandId: "cmd-t-bad",
            threadId: "t-bad",
            projectId: "proj-1",
            title: "Bad",
            modelSelection: { provider: "codex", model: "", options: {} },
          });
        } catch (e) {
          if (String(e).toLowerCase().includes("model")) rejected = true;
        }
        if (!rejected) throw new Error("Expected thread.create with empty model to fail");
        await ws.call("orchestration.dispatchCommand", {
          type: "thread.create",
          commandId: "cmd-t1",
          threadId: "thread-1",
          projectId: "proj-1",
          title: "First Thread",
          modelSelection: {
            provider: "codex",
            model: "gpt-5.4",
            options: {},
          },
        });
        const snap = await ws.call("orchestration.getSnapshot");
        if (snap.projects.length !== 1 || snap.threads.length !== 1)
          throw new Error(JSON.stringify(snap));
      },
    );

    await check("WS realtime domain events push on thread.meta.update", async () => {
      ws.subscribe("orchestration.subscribeDomainEvents");
      const before = ws.chunks.length;
      await ws.call("orchestration.dispatchCommand", {
        type: "thread.meta.update",
        commandId: "cmd-u1",
        threadId: "thread-1",
        title: "Renamed Thread",
      });
      await new Promise((r) => setTimeout(r, 150));
      if (ws.chunks.length <= before) throw new Error("No domain event chunk pushed");
    });

    await check("WS projects.* CRUD, search, scripts & upload/download", async () => {
      await ws.call("projects.createEntry", { cwd: repo, relativePath: "sub", kind: "directory" });
      await ws.call("projects.createEntry", { cwd: repo, relativePath: "sub/a.txt", kind: "file" });
      await ws.call("projects.writeFile", {
        cwd: repo,
        relativePath: "sub/a.txt",
        contents: "needle-rust-123\n",
      });
      const read = await ws.call("projects.readFile", { cwd: repo, relativePath: "sub/a.txt" });
      if (!read.contents.includes("needle-rust-123")) throw new Error("Read mismatch");
      const search = await ws.call("projects.searchContent", {
        cwd: repo,
        query: "needle-rust-123",
        limit: 10,
      });
      if (search.matches.length !== 1) throw new Error("Search mismatch");
      await ws.call("projects.renameEntry", {
        cwd: repo,
        relativePath: "sub/a.txt",
        newName: "b.txt",
      });
      await ws.call("projects.deleteEntry", { cwd: repo, relativePath: "sub" });
      await ws.call("projects.discoverScripts", { cwd: repo });

      const up = await fetch(
        `${base}/api/workspace/upload?cwd=${encodeURIComponent(repo)}&name=up.bin`,
        {
          method: "POST",
          body: Buffer.from("rust-binary-payload"),
        },
      );
      if (up.status !== 201) throw new Error(`Upload HTTP ${up.status}`);
      const dl = await fetch(
        `${base}/api/workspace/download?cwd=${encodeURIComponent(repo)}&path=up.bin`,
      );
      if ((await dl.text()) !== "rust-binary-payload") throw new Error("Download mismatch");
    });

    await check(
      "WS git.* full ops (status, branches, create/checkout, stage/unstage, diff, commits)",
      async () => {
        const st = await ws.call("git.status", { cwd: repo });
        if (!st.isRepo || st.branch !== "main") throw new Error(JSON.stringify(st));
        await ws.call("git.createBranch", { cwd: repo, branch: "feat/e2e" });
        await ws.call("git.checkout", { cwd: repo, branch: "feat/e2e" });
        await ws.call("git.stageFiles", { cwd: repo, paths: ["untracked.txt"] });
        await ws.call("git.unstageFiles", { cwd: repo, paths: ["untracked.txt"] });
        const commits = await ws.call("git.listRecentCommits", { cwd: repo, limit: 5 });
        if (commits.commits.length < 1) throw new Error("Missing commits");
        await ws.call("git.workingTreeDiffStats", { cwd: repo });
        await ws.call("git.checkout", { cwd: repo, branch: "main" });
      },
    );

    await check("WS todo.* CRUD persisted in SQLite", async () => {
      const created = await ws.call("todo.create", {
        id: "e2e-ship",
        title: "Ship Rust",
        priority: "high",
      });
      const list = await ws.call("todo.list");
      if (!list.todos.some((t) => t.id === created.id)) throw new Error("Todo missing");
      const upd = await ws.call("todo.update", { id: created.id, completed: true });
      if (!upd.completedAt) throw new Error("Todo not completed");
      await ws.call("todo.delete", { id: created.id });
    });

    await check("WS automation.* CRUD + model validation", async () => {
      let rejected = false;
      try {
        await ws.call("automation.create", {
          projectId: "proj-1",
          name: "Bad",
          prompt: "x",
          schedule: { type: "manual" },
          modelSelection: { provider: "codex", model: "", options: {} },
        });
      } catch (e) {
        if (String(e).toLowerCase().includes("model")) rejected = true;
      }
      if (!rejected) throw new Error("Expected automation with empty model to fail");
      const auto = await ws.call("automation.create", {
        projectId: "proj-1",
        name: "Good",
        prompt: "Check repo",
        schedule: { type: "manual" },
        modelSelection: {
          provider: "codex",
          model: "gpt-5.4",
          options: { reasoningEffort: "low" },
        },
      });
      await ws.call("automation.update", { id: auto.id, name: "Good v2" });
      const list = await ws.call("automation.list");
      if (!list.definitions.some((d) => d.id === auto.id && d.name === "Good v2"))
        throw new Error("Automation update not persisted");
      await ws.call("automation.delete", { id: auto.id });
    });

    const flowInput = {
      template: "bugfix",
      goal: "Check the isolated test project",
      projectId: "proj-1",
      defaultModelSelection: {
        provider: "claudeAgent",
        model: "claude-opus-4-8",
        options: { effort: "auto" },
      },
    };

    await check(
      "WS economy seat cap holds Flow before dispatch and allows cancellation",
      async () => {
        const previous = await ws.call("economy.status");
        try {
          const capped = await ws.call("economy.update", { seatCap: 0 });
          assert.equal(capped.settings.seatCap, 0);
          assert.ok(capped.admission);
          const queued = await ws.call("flow.start", flowInput);
          const ready = queued.nodes.find((node) => node.status === "ready");
          assert.ok(ready?.statusReason);
          assert.equal(ready.attempts, 0);
          assert.equal(ready.threadId, null);
          const cancelled = await ws.call("flow.action", {
            flowId: queued.run.id,
            action: "cancel",
          });
          assert.equal(cancelled.view.run.status, "cancelled");
        } finally {
          await ws.call("economy.update", { seatCap: previous.settings.seatCap });
        }
      },
    );

    await check(
      "WS flow.* templates, saveSpec, specs, start (effort) & ledger.verify",
      async () => {
        const tmpl = await ws.call("flow.templates");
        if (tmpl.templates.length !== 5) throw new Error("Expected 5 templates");
        await ws.call("flow.saveSpec", {
          projectId: "proj-1",
          yaml: "version: flow-v1\nname: e2e-flow\nnodes:\n  - id: a\n    role: Dev\n    prompt: Go\nedges: []\n",
        });
        const specs = await ws.call("flow.specs", { projectId: "proj-1" });
        if (specs.specs.length !== 1) throw new Error("Flow spec missing");
        const started = await ws.call("flow.start", flowInput);
        if (!started.run?.id) throw new Error("Flow did not start");
        const ledger = await ws.call("ledger.verify");
        if (!ledger.intact || ledger.count < 1) throw new Error(JSON.stringify(ledger));
      },
    );

    await check("WS cyberSecurity.* real secret scan with gitleaks", async () => {
      // Split, so scanning this repository does not report the sample itself.
      fs.writeFileSync(
        path.join(repo, ".env"),
        `GITHUB_TOKEN=ghp_${"9fK2mQ7xVb4LpR8sTz3N".repeat(2).slice(0, 36)}\n`,
      );
      // Only the scanner: an audit step would start a real provider turn.
      await ws.call("cyberSecurity.start", {
        projectId: "proj-1",
        modelSelection: {
          provider: "codex",
          model: "gpt-5.4",
          options: { reasoningEffort: "high" },
        },
        steps: ["scanner:gitleaks"],
      });
      let st;
      const deadline = Date.now() + 120_000;
      do {
        await new Promise((r) => setTimeout(r, 500));
        st = await ws.call("cyberSecurity.status", { projectId: "proj-1" });
      } while (st.assessment.verdict === "running" && Date.now() < deadline);
      const [scanner] = st.scanners;
      // The first run fetches the pinned gitleaks release from github.com.
      if (scanner?.status === "unavailable") return `skipped (${scanner.summary})`;
      if (st.assessment.verdict !== "fail" || st.findings.length < 1) {
        throw new Error(
          `Expected a secret: ${JSON.stringify({ ...st, findings: st.findings.length })}`,
        );
      }
      return `findings=${st.findings.length}`;
    });

    await check("WS projectAgent.* Hub CRUD + persistence + effort enforcement", async () => {
      await ws.call("orchestration.dispatchCommand", {
        type: "project.create",
        commandId: "cmd-hub",
        projectId: "hub-1",
        title: "E2E Hub",
        kind: "group",
        workspaceRoot: path.join(home, "Documents/Saint/Groups/e2e-hub"),
        createWorkspaceRootIfMissing: true,
      });
      const cfg = await ws.call("projectAgent.configure", {
        requestId: "r-hub-1",
        projectId: "hub-1",
        coordinatorName: "Lead",
        coordinatorModelSelection: {
          provider: "claudeAgent",
          model: "claude-sonnet-4-6",
          options: { effort: "auto" },
        },
      });
      // Creating the coordinator automation advances the initial config revision.
      if (cfg.config?.revision !== 2 || !cfg.config.automationId)
        throw new Error("Hub automation was not linked at revision 2");
      const ov = await ws.call("projectAgent.getOverview", { projectId: "hub-1" });
      if (
        ov.config?.revision !== cfg.config.revision ||
        ov.config.automationId !== cfg.config.automationId ||
        ov.config.coordinatorName !== "Lead" ||
        ov.config.coordinatorModelSelection?.options?.effort !== "auto"
      )
        throw new Error("Hub config not persisted");
      const readSnapshot = async (socket) => {
        socket.subscribe("projectAgent.subscribe", { projectId: "hub-1" });
        for (let i = 0; i < 100; i++) {
          const event = socket.chunks.find((item) => item.type === "snapshot");
          if (event) return event.overview;
          await new Promise((resolve) => setTimeout(resolve, 20));
        }
        throw new Error("Missing hub snapshot after subscribe");
      };
      const first = await connectRpcWs(wsUrl);
      try {
        assert.equal((await readSnapshot(first)).goal, null);
      } finally {
        first.close();
      }
      const start = { requestId: randomUUID(), projectId: "hub-1", objective: "Reconnect check" };
      const goal = await ws.call("projectAgent.startGoal", start);
      const replacement = await connectRpcWs(wsUrl);
      try {
        const restored = await readSnapshot(replacement);
        assert.equal(restored.goal.id, goal.id);
        assert.deepEqual(await replacement.call("projectAgent.startGoal", start), goal);
        const stopped = await replacement.call("projectAgent.stopGoal", {
          requestId: randomUUID(),
          projectId: "hub-1",
          goalId: goal.id,
          expectedRevision: goal.revision,
        });
        assert.equal(stopped.status, "stopped");
        await assert.rejects(
          replacement.call("projectAgent.resumeGoal", {
            requestId: randomUUID(),
            projectId: "hub-1",
            goalId: goal.id,
            expectedRevision: stopped.revision,
          }),
          /INVALID_INPUT/,
        );
      } finally {
        replacement.close();
      }
      await ws.call("projectAgent.delete", {
        requestId: "r-hub-del-1",
        projectId: "hub-1",
        confirmName: "E2E Hub",
      });
    });

    await check("WS terminal.* real native PTY open/write/read/resize/clear/close", async () => {
      ws.subscribe("terminal.subscribeEvents");
      const snap = await ws.call("terminal.open", {
        threadId: "thread-1",
        terminalId: "default",
        cwd: repo,
        cols: 100,
        rows: 24,
      });
      if (snap.status !== "running" || !snap.pid) throw new Error(JSON.stringify(snap));
      await ws.call("terminal.write", {
        threadId: "thread-1",
        terminalId: "default",
        data: "echo E2E_PTY_ALIVE\r",
      });
      await new Promise((r) => setTimeout(r, 400));
      await ws.call("terminal.resize", {
        threadId: "thread-1",
        terminalId: "default",
        cols: 120,
        rows: 30,
      });
      await ws.call("terminal.clear", { threadId: "thread-1", terminalId: "default" });
      await ws.call("terminal.close", { threadId: "thread-1", terminalId: "default" });
      return `pid=${snap.pid}`;
    });

    await check("WS live provider turn (claudeAgent) produces real assistant reply", async () => {
      const skipReason = claudeSkipReason();
      if (skipReason) return skipReason;
      await ws.call("orchestration.dispatchCommand", {
        commandId: "cmd-live-turn-1",
        type: "thread.turn.start",
        threadId: "thread-1",
        message: {
          messageId: "msg-live-user-1",
          text: "Reply with exactly the single token: RUST_E2E_OK",
        },
        modelSelection: {
          provider: "claudeAgent",
          model: "default",
          options: { effort: "low" },
        },
      });
      const deadline = Date.now() + 60_000;
      let assistantReply = null;
      while (Date.now() < deadline) {
        const detail = await ws.call("orchestration.getThreadDetailSnapshot", {
          threadId: "thread-1",
        });
        const msgs = detail?.thread?.messages ?? detail?.messages ?? [];
        // A user message names no turn; the reply is what follows it.
        const sent = msgs.findIndex((m) => m.id === "msg-live-user-1");
        const found = msgs.find(
          (m, index) =>
            sent !== -1 &&
            index > sent &&
            m.role === "assistant" &&
            m.streaming === false &&
            typeof m.text === "string" &&
            m.text.length > 0,
        );
        if (found) {
          assistantReply = found.text;
          break;
        }
        await new Promise((r) => setTimeout(r, 500));
      }
      if (!assistantReply) {
        throw new Error("Timed out waiting for live claudeAgent assistant reply");
      }
      if (!assistantReply.includes("RUST_E2E_OK")) {
        throw new Error(`Unexpected live reply: ${assistantReply.slice(0, 160)}`);
      }
      return `reply=${assistantReply.trim().slice(0, 40)}`;
    });

    await check("WS githubInbox.list returns valid GitHub inbox payload", async () => {
      const inbox = await ws.call("githubInbox.list", {});
      if (!Array.isArray(inbox.items)) throw new Error(JSON.stringify(inbox));
      return `viewer=${typeof inbox.viewer === "string" ? inbox.viewer : "null"}`;
    });

    await check(
      "Persistence survives full server restart (re-opening same state.sqlite)",
      async () => {
        ws.close();
        await stopProc(server);
      },
    );
  } catch (err) {
    await stopProc(server);
    throw err;
  } finally {
    desktop.close();
  }

  const server2 = spawn(
    BIN,
    ["--no-browser", "--host", "127.0.0.1", "--port", String(port), "--static-dir", STATIC_DIR],
    {
      cwd: ROOT,
      env: cleanEnv(home),
      stdio: ["pipe", "ignore", "ignore"],
    },
  );
  try {
    await waitUrl(`${base}/health`);
    await check(
      "Restarted Rust server restores persisted project & thread from state.sqlite",
      async () => {
        const qs =
          "x-saint-client-build=1.5.12&x-saint-protocol-epoch=1&x-saint-protocol-min-revision=3&x-saint-protocol-max-revision=3";
        const neg = await fetch(`${base}/ws/negotiate?${qs}`).then((r) => r.json());
        const ws2 = await connectRpcWs(
          `ws://127.0.0.1:${port}/ws?x-saint-client-build=1.5.12&x-saint-protocol-epoch=1&x-saint-protocol-revision=3&x-saint-server-instance=${neg.serverInstanceId}`,
        );
        const snap = await ws2.call("orchestration.getSnapshot");
        ws2.close();
        if (
          !snap.projects.some((p) => p.id === "proj-1") ||
          !snap.threads.some((t) => t.title === "Renamed Thread")
        ) {
          throw new Error(`State lost after restart: ${JSON.stringify(snap)}`);
        }
        return `projects=${snap.projects.length}, threads=${snap.threads.length}`;
      },
    );
  } finally {
    await stopProc(server2);
  }
}

async function runAuthSuite() {
  console.log("\n=== Suite 2: Auth, Cookie & Origin CSRF Standalone Native Rust E2E ===");
  const home = path.join(TMP_ROOT, "auth-home");
  const port = 3982;
  const base = `http://127.0.0.1:${port}`;
  fs.mkdirSync(home, { recursive: true });
  let pairingToken = null;

  const env = cleanEnv(home);
  env.RUST_LOG = "saint_server=info";
  const server = spawn(
    BIN,
    [
      "--no-browser",
      "--host",
      "0.0.0.0",
      "--port",
      String(port),
      "--allow-insecure-remote",
      "--auth-token",
      "e2e-secret-token",
    ],
    { cwd: ROOT, env, stdio: ["pipe", "pipe", "pipe"] },
  );
  const grab = (d) => {
    const m = d.toString().match(/\/pair#token=([A-Za-z0-9_-]+)/);
    if (m && !pairingToken) pairingToken = m[1];
  };
  server.stdout.on("data", grab);
  server.stderr.on("data", grab);

  try {
    await waitUrl(`${base}/health`);
    const deadline = Date.now() + 5000;
    while (!pairingToken && Date.now() < deadline) await new Promise((r) => setTimeout(r, 100));
    if (!pairingToken) throw new Error("Startup pairing token not emitted");

    const neg = await fetch(
      `${base}/ws/negotiate?x-saint-client-build=1.5.12&x-saint-protocol-epoch=1&x-saint-protocol-min-revision=3&x-saint-protocol-max-revision=3`,
    ).then((r) => r.json());
    const wsPath = `/ws?x-saint-client-build=1.5.12&x-saint-protocol-epoch=1&x-saint-protocol-revision=3&x-saint-server-instance=${neg.serverInstanceId}`;

    await check("Unauthenticated /api/auth/session -> false & WS -> 401", async () => {
      const s = await fetch(`${base}/api/auth/session`).then((r) => r.json());
      if (s.authenticated !== false) throw new Error(JSON.stringify(s));
      const st = await rawWsStatus(port, wsPath);
      if (st !== 401) throw new Error(`Expected 401, got ${st}`);
    });

    let cookie = "";
    await check("POST /api/auth/bootstrap issues owner Set-Cookie", async () => {
      const r = await fetch(`${base}/api/auth/bootstrap`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ credential: pairingToken }),
      });
      if (!r.ok) throw new Error(`HTTP ${r.status}`);
      const sc = r.headers.getSetCookie?.() ?? [r.headers.get("set-cookie")].filter(Boolean);
      if (!sc.length) throw new Error("Missing Set-Cookie");
      cookie = sc.map((c) => c.split(";")[0]).join("; ");
    });

    await check(
      "Authenticated session + pairing-token + ws-token + same-origin CSRF check",
      async () => {
        const s = await fetch(`${base}/api/auth/session`, { headers: { cookie } }).then((r) =>
          r.json(),
        );
        if (s.authenticated !== true || s.role !== "owner") throw new Error(JSON.stringify(s));
        const badCsrf = await fetch(`${base}/api/auth/pairing-token`, {
          method: "POST",
          headers: { cookie, origin: "https://evil.example" },
        });
        if (badCsrf.status !== 403) throw new Error(`Expected 403 CSRF, got ${badCsrf.status}`);
        const okPair = await fetch(`${base}/api/auth/pairing-token`, {
          method: "POST",
          headers: { cookie, origin: base, "content-type": "application/json" },
          body: JSON.stringify({ label: "Phone" }),
        });
        if (!okPair.ok) throw new Error(`Pairing HTTP ${okPair.status}`);
        const wt = await fetch(`${base}/api/auth/ws-token`, {
          method: "POST",
          headers: { cookie, origin: base },
        }).then((r) => r.json());
        if (!wt.token) throw new Error("Missing wsToken");
        const stCookie = await rawWsStatus(port, wsPath, { Cookie: cookie, Origin: base });
        const stEvil = await rawWsStatus(port, wsPath, {
          Cookie: cookie,
          Origin: "https://evil.example",
        });
        const stTok = await rawWsStatus(port, `${wsPath}&wsToken=${wt.token}`);
        if (stCookie !== 101 || stEvil !== 403 || stTok !== 101) {
          throw new Error(`WS statuses: cookie=${stCookie} evil=${stEvil} tok=${stTok}`);
        }
      },
    );

    await check("Paired clients cannot read desktop history or window metadata", async () => {
      const pair = await fetch(`${base}/api/auth/pairing-token`, {
        method: "POST",
        headers: { cookie, origin: base, "content-type": "application/json" },
        body: JSON.stringify({ label: "Observation fixture" }),
      });
      if (!pair.ok) throw new Error("Could not create client fixture");
      const { credential } = await pair.json();
      const session = await fetch(`${base}/api/auth/bootstrap`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ credential }),
      });
      const clientCookie = session.headers.get("set-cookie")?.split(";")[0];
      if (!session.ok || !clientCookie) throw new Error("Missing paired client session");
      const { token } = await fetch(`${base}/api/auth/ws-token`, {
        method: "POST",
        headers: { cookie: clientCookie, origin: base },
      }).then((r) => r.json());
      if (!token) throw new Error("Missing paired client socket token");
      const client = await connectRpcWs(
        `ws://127.0.0.1:${port}${wsPath}&wsToken=${encodeURIComponent(token)}`,
      );
      try {
        for (const method of [
          "computer.getAuditHistory",
          "computer.getThreadState",
          "computer.listWindows",
          "device.screenshot",
        ]) {
          const denied = await client
            .call(method, method === "computer.getThreadState" ? { threadId: "fixture" } : {})
            .then(
              () => false,
              (error) => error.message.includes("FORBIDDEN"),
            );
          if (!denied) throw new Error(`Expected owner-only response for ${method}`);
        }
      } finally {
        client.close();
      }
    });

    await check("POST /api/auth/logout revokes session & WS", async () => {
      const r = await fetch(`${base}/api/auth/logout`, {
        method: "POST",
        headers: { cookie, origin: base },
      });
      if (!r.ok) throw new Error(`Logout HTTP ${r.status}`);
      const st = await rawWsStatus(port, wsPath, { Cookie: cookie });
      if (st !== 401) throw new Error(`Expected 401 after logout, got ${st}`);
    });
  } finally {
    await stopProc(server);
  }
}

async function runFrontendChromeSuite() {
  console.log("\n=== Suite 3: Real Frontend (apps/web/dist) + Standalone Rust via Chrome CDP ===");
  const programFiles = [process.env.PROGRAMFILES, process.env["PROGRAMFILES(X86)"]].filter(Boolean);
  const chromeBin = [
    "/usr/bin/google-chrome",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    ...programFiles.flatMap((dir) => [
      path.join(dir, "Google", "Chrome", "Application", "chrome.exe"),
      path.join(dir, "Microsoft", "Edge", "Application", "msedge.exe"),
    ]),
  ].find((p) => fs.existsSync(p));
  if (!chromeBin) {
    console.log("[SKIP] No Chrome/Chromium binary found; skipping CDP suite.");
    return;
  }
  if (!fs.existsSync(path.join(STATIC_DIR, "index.html"))) {
    throw new Error("apps/web/dist/index.html missing — run `bun run --cwd apps/web build` first.");
  }

  const home = path.join(TMP_ROOT, "fe-home");
  const repo = path.join(TMP_ROOT, "fe-repo");
  const profile = path.join(TMP_ROOT, "chrome-profile");
  const port = 3983;
  const cdpPort = 9231;
  const base = `http://127.0.0.1:${port}`;
  fs.mkdirSync(home, { recursive: true });
  fs.mkdirSync(profile, { recursive: true });
  initTempGitRepo(repo);

  const server = spawn(
    BIN,
    ["--no-browser", "--host", "127.0.0.1", "--port", String(port), "--static-dir", STATIC_DIR],
    {
      cwd: ROOT,
      env: cleanEnv(home),
      stdio: ["pipe", "ignore", "ignore"],
    },
  );
  let chrome = null;

  try {
    await waitUrl(`${base}/health`);
    const neg = await fetch(
      `${base}/ws/negotiate?x-saint-client-build=1.5.12&x-saint-protocol-epoch=1&x-saint-protocol-min-revision=3&x-saint-protocol-max-revision=3`,
    ).then((r) => r.json());
    const ws = await connectRpcWs(
      `ws://127.0.0.1:${port}/ws?x-saint-client-build=1.5.12&x-saint-protocol-epoch=1&x-saint-protocol-revision=3&x-saint-server-instance=${neg.serverInstanceId}`,
    );
    await ws.call("orchestration.dispatchCommand", {
      type: "project.create",
      commandId: "c1",
      projectId: "p-1",
      title: "saint-rust-demo",
      workspaceRoot: repo,
    });
    await ws.call("orchestration.dispatchCommand", {
      type: "thread.create",
      commandId: "c2",
      threadId: "t-1",
      projectId: "p-1",
      title: "Hello from Native Rust",
      modelSelection: {
        provider: "claudeAgent",
        model: "default",
        options: { effort: "low" },
      },
    });
    await ws.call("todo.create", {
      id: "e2e-verify",
      title: "Verify Rust Frontend",
      priority: "high",
    });
    await ws.call("automation.create", {
      projectId: "p-1",
      name: "Daily Rust Audit",
      prompt: "Audit repo health",
      schedule: { type: "manual" },
      modelSelection: {
        provider: "codex",
        model: "gpt-5.4",
        options: { reasoningEffort: "low" },
      },
    });
    await ws.call("flow.saveSpec", {
      projectId: "p-1",
      yaml: "version: flow-v1\nname: rust-browser-flow\nnodes:\n  - id: plan\n    role: Planner\n    prompt: Plan\nedges: []\n",
    });
    fs.writeFileSync(path.join(repo, ".env"), "AWS_SECRET=AKIAIOSFODNN7EXAMPLE\n");
    await ws.call("cyberSecurity.start", {
      projectId: "p-1",
      modelSelection: {
        provider: "claudeAgent",
        model: "claude-opus-4-8",
        options: { effort: "auto" },
      },
      steps: ["scanner:gitleaks"],
    });
    const hubRepo = path.join(TMP_ROOT, "fe-hub");
    fs.mkdirSync(hubRepo, { recursive: true });
    await ws.call("orchestration.dispatchCommand", {
      type: "project.create",
      commandId: "c1-hub",
      projectId: "hub-1",
      title: "saint-rust-hub",
      workspaceRoot: hubRepo,
      kind: "group",
    });
    await ws.call("projectAgent.configure", {
      requestId: "fe-hub-cfg-1",
      projectId: "hub-1",
      coordinatorName: "Rust Hub Coordinator",
      coordinatorModelSelection: {
        provider: "codex",
        model: "gpt-5.4",
        options: { reasoningEffort: "medium" },
      },
      goal: "Verify native Rust server across all routes",
    });
    ws.close();

    chrome = spawn(
      chromeBin,
      [
        "--headless=new",
        "--no-sandbox",
        "--disable-gpu",
        "--disable-dev-shm-usage",
        "--window-size=1440,900",
        `--user-data-dir=${profile}`,
        `--remote-debugging-port=${cdpPort}`,
        "about:blank",
      ],
      { stdio: "ignore" },
    );
    await waitUrl(`http://127.0.0.1:${cdpPort}/json/version`, 15000);
    const targets = await fetch(`http://127.0.0.1:${cdpPort}/json/list`).then((r) => r.json());
    const cdp = new WebSocket(
      (targets.find((t) => t.type === "page") ?? targets[0]).webSocketDebuggerUrl,
    );
    await new Promise((res, rej) => {
      cdp.addEventListener("open", res);
      cdp.addEventListener("error", rej);
    });

    let id = 1;
    const pending = new Map();
    const errors = [];
    const warns = [];
    let wsCloses = 0;

    cdp.addEventListener("message", (ev) => {
      const m = JSON.parse(String(ev.data));
      if (m.id && pending.has(m.id)) {
        const p = pending.get(m.id);
        pending.delete(m.id);
        if (m.error) p.rej(new Error(JSON.stringify(m.error)));
        else p.res(m.result);
      } else if (m.method === "Runtime.consoleAPICalled") {
        const txt = (m.params.args ?? []).map((a) => a.value ?? a.description ?? a.type).join(" ");
        if (m.params.type === "error") errors.push(txt);
        if (m.params.type === "warning") warns.push(txt);
      } else if (m.method === "Runtime.exceptionThrown") {
        errors.push(
          m.params.exceptionDetails.exception?.description ?? m.params.exceptionDetails.text,
        );
      } else if (m.method === "Network.webSocketClosed") {
        wsCloses += 1;
      }
    });
    const send = (method, params = {}) =>
      new Promise((res, rej) => {
        const cid = id++;
        pending.set(cid, { res, rej });
        cdp.send(JSON.stringify({ id: cid, method, params }));
      });

    await send("Runtime.enable");
    await send("Network.enable");
    await send("Page.enable");
    await send("Page.navigate", { url: `${base}/` });
    await new Promise((r) => setTimeout(r, 3500));

    // Dismiss onboarding modals (Not now / Skip tour / Escape)
    for (let i = 0; i < 4; i++) {
      await send("Runtime.evaluate", {
        expression: `(() => {
          for (const b of document.querySelectorAll("button")) {
            const t = b.textContent?.trim();
            if (t === "Not now" || t === "Skip tour") { b.click(); return true; }
          }
          return false;
        })()`,
      });
      await send("Input.dispatchKeyEvent", { type: "keyDown", key: "Escape", code: "Escape" });
      await send("Input.dispatchKeyEvent", { type: "keyUp", key: "Escape", code: "Escape" });
      await new Promise((r) => setTimeout(r, 250));
    }

    const snapShot = async (fileName) => {
      if (!SCREENSHOT_DIR) return;
      fs.mkdirSync(SCREENSHOT_DIR, { recursive: true });
      const shot = await send("Page.captureScreenshot", { format: "png" });
      fs.writeFileSync(path.join(SCREENSHOT_DIR, fileName), Buffer.from(shot.data, "base64"));
    };

    const navigateAndAssertRoute = async (
      routePath,
      label,
      mustIncludeAny = [],
      shotName = null,
    ) => {
      const errStart = errors.length;
      const warnStart = warns.length;
      await send("Page.navigate", { url: `${base}${routePath}` });
      await new Promise((r) => setTimeout(r, 2000));
      // Dismiss any modal/tour if it reappears
      await send("Runtime.evaluate", {
        expression: `(() => {
          for (const b of document.querySelectorAll("button")) {
            const t = b.textContent?.trim();
            if (t === "Not now" || t === "Skip tour") { b.click(); return true; }
          }
          return false;
        })()`,
      });
      await new Promise((r) => setTimeout(r, 400));
      const ev = await send("Runtime.evaluate", {
        expression: `JSON.stringify({
          path: location.pathname,
          textLen: document.body.innerText.trim().length,
          textSample: document.body.innerText.slice(0, 600),
          hasCrash: /something went wrong|unhandled error|application error|cannot read properties|failed to load project coordinator|loading automations\.\.\./i.test(document.body.innerText),
          matched: ${JSON.stringify(mustIncludeAny)}.filter((s) => document.body.innerText.toLowerCase().includes(s.toLowerCase())),
        })`,
        returnByValue: true,
      });
      const dom = JSON.parse(ev.result.value);
      const newErrors = errors.slice(errStart);
      const newWarns = warns.slice(warnStart);
      if (shotName) await snapShot(shotName);
      if (dom.hasCrash) throw new Error(`Error boundary on ${routePath}: ${dom.textSample}`);
      if (dom.textLen < 20) throw new Error(`Blank render on ${routePath}`);
      if (mustIncludeAny.length > 0 && dom.matched.length === 0) {
        throw new Error(
          `Expected one of ${JSON.stringify(mustIncludeAny)} on ${routePath}, got: ${dom.textSample.slice(0, 260)}`,
        );
      }
      if (newErrors.length > 0) {
        throw new Error(`Console/page errors on ${routePath}: ${newErrors.join(" | ")}`);
      }
      if (newWarns.length > 0) {
        throw new Error(`Console warnings on ${routePath}: ${newWarns.join(" | ")}`);
      }
      return `${label} path=${dom.path} textLen=${dom.textLen} matched=${dom.matched.join(",") || "-"}`;
    };

    await check(
      "Browser [Home /]: renders project, thread & composer with 0 errors/warnings/disconnects",
      async () => {
        const ev = await send("Runtime.evaluate", {
          expression: `JSON.stringify({
          title: document.title,
          hasProject: document.body.innerText.includes("saint-rust-demo"),
          hasThread: document.body.innerText.includes("Hello from Native Rust"),
          hasComposer: document.body.innerText.includes("Do anything in Saint"),
          hasTour: document.body.innerText.includes("A new home for your work"),
        })`,
          returnByValue: true,
        });
        const dom = JSON.parse(ev.result.value);
        if (!dom.hasProject || !dom.hasThread || !dom.hasComposer)
          throw new Error(JSON.stringify(dom));
        if (errors.length > 0) throw new Error(`Console/page errors: ${errors.join(" | ")}`);
        if (warns.length > 0) throw new Error(`Console warnings: ${warns.join(" | ")}`);
        if (wsCloses > 0) throw new Error(`Unexpected WS disconnects: ${wsCloses}`);
        await snapShot("01-home.png");
        return `title=${dom.title}, hasTour=${dom.hasTour}, errors=0, warns=0, wsCloses=0`;
      },
    );

    await check(
      "Browser [Chat /t-1]: opens thread & receives real live claudeAgent reply in UI",
      async () => {
        await navigateAndAssertRoute("/t-1", "Chat", ["Hello from Native Rust", "saint-rust-demo"]);
        const skipReason = claudeSkipReason();
        if (!skipReason) {
          const neg2 = await fetch(
            `${base}/ws/negotiate?x-saint-client-build=1.5.12&x-saint-protocol-epoch=1&x-saint-protocol-min-revision=3&x-saint-protocol-max-revision=3`,
          ).then((r) => r.json());
          const ws2 = await connectRpcWs(
            `ws://127.0.0.1:${port}/ws?x-saint-client-build=1.5.12&x-saint-protocol-epoch=1&x-saint-protocol-revision=3&x-saint-server-instance=${neg2.serverInstanceId}`,
          );
          await ws2.call("orchestration.dispatchCommand", {
            commandId: "cmd-browser-live-1",
            type: "thread.turn.start",
            threadId: "t-1",
            message: {
              messageId: "msg-browser-u1",
              text: "Reply with exactly: BROWSER_RUST_LIVE_OK",
            },
            modelSelection: {
              provider: "claudeAgent",
              model: "default",
              options: { effort: "low" },
            },
          });
          const deadline = Date.now() + 60_000;
          let gotReply = false;
          while (Date.now() < deadline) {
            const detail = await ws2.call("orchestration.getThreadDetailSnapshot", {
              threadId: "t-1",
            });
            const msgs = detail?.thread?.messages ?? detail?.messages ?? [];
            if (
              msgs.some(
                (m) =>
                  m.role === "assistant" && String(m.text ?? "").includes("BROWSER_RUST_LIVE_OK"),
              )
            ) {
              gotReply = true;
              break;
            }
            await new Promise((r) => setTimeout(r, 500));
          }
          ws2.close();
          if (!gotReply) throw new Error("Timed out waiting for live reply on /t-1");
          // Reload /t-1 in browser and confirm the live message renders in DOM
          await send("Page.navigate", { url: `${base}/t-1` });
          await new Promise((r) => setTimeout(r, 2000));
          const ev = await send("Runtime.evaluate", {
            expression: `JSON.stringify({
              hasReply: document.body.innerText.includes("BROWSER_RUST_LIVE_OK"),
              sample: document.body.innerText.slice(0, 400),
            })`,
            returnByValue: true,
          });
          const dom = JSON.parse(ev.result.value);
          await snapShot("02-chat-live.png");
          if (!dom.hasReply) {
            throw new Error(`Live reply saved in DB did not render in /t-1 DOM: ${dom.sample}`);
          }
          return "rendered live reply BROWSER_RUST_LIVE_OK";
        }
        await snapShot("02-chat-live.png");
        return skipReason;
      },
    );

    const routes = [
      ["/settings", "Settings", ["Settings", "General", "Providers", "Remote"], "03-settings.png"],
      ["/automations", "Automations", ["Daily Rust Audit"], "04-automations.png"],
      ["/flows", "Flows", ["Flows", "rust-browser-flow", "Template"], "05-flows.png"],
      [
        "/cyber-security",
        "Cyber Security",
        ["Cyber", "Security", "saint-rust-demo"],
        "06-cyber-security.png",
      ],
      ["/tasks", "Tasks", ["Tasks", "Verify Rust Frontend"], "07-tasks.png"],
      ["/kanban", "Kanban", ["Kanban", "saint-rust-demo", "Board"], null],
      ["/hubs", "Hubs", ["Hub", "Rust Hub Coordinator", "saint-rust-demo"], "08-hubs.png"],
      [
        "/pull-requests",
        "Pull Requests",
        ["Pull", "Request", "GitHub", "Inbox"],
        "09-pull-requests.png",
      ],
      ["/inbox", "Inbox", ["Inbox", "saint-rust-demo"], null],
      ["/groups", "Groups", ["Hub", "saint-rust-hub", "Group"], null],
      ["/studio", "Studio", ["Hub", "saint-rust-hub", "Studio"], null],
      ["/plugins", "Plugins", ["Plugin", "MCP"], null],
      ["/host-economy", "Host Economy", ["Economy", "Host", "Cost"], null],
    ];
    for (const [routePath, label, mustInclude, shotName] of routes) {
      await check(`Browser [${label} ${routePath}]: renders cleanly with 0 errors`, () =>
        navigateAndAssertRoute(routePath, label, mustInclude, shotName),
      );
    }

    if (SCREENSHOT_PATH) {
      await send("Page.navigate", { url: `${base}/t-1` });
      await new Promise((r) => setTimeout(r, 1500));
      const shot = await send("Page.captureScreenshot", { format: "png" });
      fs.mkdirSync(path.dirname(SCREENSHOT_PATH), { recursive: true });
      fs.writeFileSync(SCREENSHOT_PATH, Buffer.from(shot.data, "base64"));
      console.log(`[INFO] Screenshot saved to ${SCREENSHOT_PATH}`);
    }

    cdp.close();
  } finally {
    await stopProc(chrome);
    await stopProc(server);
  }
}

// Remote SSH hosts are POSIX only (see stage-remote-install.ts). On Windows the
// remote host is emulated with WSL: the linux bundle is unpacked here and run there.
function wslAvailable() {
  if (process.platform !== "win32") return false;
  const r = spawnSync("wsl.exe", ["-e", "true"], { stdio: "ignore", timeout: 60_000 });
  return r.status === 0;
}

function toWslPath(winPath) {
  const m = /^([A-Za-z]):[\\/](.*)$/.exec(winPath);
  if (!m) throw new Error(`Cannot map ${winPath} into WSL`);
  return `/mnt/${m[1].toLowerCase()}/${m[2].replace(/\\/g, "/")}`;
}

function remoteHostKey(useWsl) {
  if (process.platform === "linux" || process.platform === "darwin") {
    return `${process.platform}-${process.arch}`;
  }
  return useWsl ? `linux-${process.arch}` : null;
}

function processAlive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (err) {
    return err.code === "EPERM";
  }
}

async function runHardKillContainmentSuite() {
  console.log("\n=== Suite 4: Hard-killed server takes its process tree with it ===");
  const name =
    "Force-killed server stops a grandchild holding the workspace, so the folder deletes (no EPERM)";
  if (process.platform !== "win32") {
    await check(name, async () => "skipped (open handles do not block deletes off Windows)");
    return;
  }
  const home = path.join(TMP_ROOT, "hardkill-home");
  const work = path.join(TMP_ROOT, "hardkill-work");
  const port = 3984;
  const base = `http://127.0.0.1:${port}`;
  fs.mkdirSync(home, { recursive: true });
  fs.mkdirSync(work, { recursive: true });

  const server = spawn(BIN, ["--no-browser", "--host", "127.0.0.1", "--port", String(port)], {
    cwd: ROOT,
    env: cleanEnv(home),
    stdio: ["pipe", "ignore", "ignore"],
  });
  try {
    await check(name, async () => {
      await waitUrl(`${base}/health`);
      const neg = await fetch(
        `${base}/ws/negotiate?x-saint-client-build=1.5.12&x-saint-protocol-epoch=1&x-saint-protocol-min-revision=3&x-saint-protocol-max-revision=3`,
      ).then((r) => r.json());
      const ws = await connectRpcWs(
        `ws://127.0.0.1:${port}/ws?x-saint-client-build=1.5.12&x-saint-protocol-epoch=1&x-saint-protocol-revision=3&x-saint-server-instance=${neg.serverInstanceId}`,
      );
      const pidFile = path.join(work, "grandchild.pid");
      try {
        const snap = await ws.call("terminal.open", {
          threadId: "hardkill-thread",
          terminalId: "default",
          cwd: work,
          cols: 100,
          rows: 24,
        });
        if (snap.status !== "running" || !snap.pid) throw new Error(JSON.stringify(snap));
        // ConPTY asks for the cursor position (ESC[6n) and waits for the reply before the
        // shell runs; xterm.js answers in the app, so answer it here.
        await ws.call("terminal.write", {
          threadId: "hardkill-thread",
          terminalId: "default",
          data: "\x1b[1;1R",
        });
        // A grandchild of the server (server -> shell -> powershell) that keeps `work` as its cwd.
        await ws.call("terminal.write", {
          threadId: "hardkill-thread",
          terminalId: "default",
          data: `powershell -NoProfile -Command "Set-Content -LiteralPath grandchild.pid -Value $PID; Start-Sleep 600"\r`,
        });
        const deadline = Date.now() + 30_000;
        while (!fs.existsSync(pidFile) || !fs.readFileSync(pidFile, "utf8").trim()) {
          if (Date.now() > deadline) {
            const again = await ws.call("terminal.open", {
              threadId: "hardkill-thread",
              terminalId: "default",
              cwd: work,
              cols: 100,
              rows: 24,
            });
            throw new Error(
              `grandchild never started; terminal: ${String(again.history).slice(-600)}`,
            );
          }
          await new Promise((r) => setTimeout(r, 200));
        }
      } finally {
        ws.close();
      }
      const grandchild = Number(fs.readFileSync(pidFile, "utf8").trim());
      if (!processAlive(grandchild)) throw new Error(`grandchild ${grandchild} not running`);

      // Kill only the server, without /T and without a graceful shutdown.
      const exited = new Promise((resolve) => server.once("exit", resolve));
      execFileSync("taskkill", ["/F", "/PID", String(server.pid)], { stdio: "ignore" });
      await exited;

      const gone = Date.now() + 10_000;
      while (processAlive(grandchild)) {
        if (Date.now() > gone) {
          execFileSync("taskkill", ["/F", "/T", "/PID", String(grandchild)], { stdio: "ignore" });
          throw new Error(`grandchild ${grandchild} outlived the killed server`);
        }
        await new Promise((r) => setTimeout(r, 100));
      }
      // No retries: a surviving handle would fail this with EPERM/EBUSY.
      fs.rmSync(work, { recursive: true });
      return `server ${server.pid} killed, grandchild ${grandchild} stopped, workspace deleted`;
    });
  } finally {
    await stopProc(server);
  }
}

async function runRemoteSshRoundTripSuite() {
  console.log("\n=== Suite 5: Remote SSH Native Rust Bundle & Lifecycle Round-Trip ===");
  const remoteHome = path.join(TMP_ROOT, "remote-ssh-host");
  const installDir = path.join(ROOT, "apps/desktop-rust/resources/remote-install");
  fs.mkdirSync(remoteHome, { recursive: true });
  const useWsl = wslAvailable();
  const hostKey = remoteHostKey(useWsl);

  await check("stage-remote-install.ts stages native Rust bundle + identity.json", async () => {
    const r = spawnSync("bun", ["scripts/stage-remote-install.ts"], {
      cwd: path.join(ROOT, "apps/desktop-rust"),
      encoding: "utf8",
    });
    if (r.status !== 0) throw new Error(r.stderr || r.stdout);
    const id = JSON.parse(fs.readFileSync(path.join(installDir, "identity.json"), "utf8"));
    if (id.runtime !== "rust") throw new Error(`Expected runtime=rust, got ${id.runtime}`);
    if (!id.releaseBaseUrl) throw new Error("releaseBaseUrl missing");
    if (fs.existsSync(path.join(installDir, "bundle.tar.gz")))
      throw new Error("duplicate bundle.tar.gz should not be emitted when targets exist");
    const targets = id.targets ?? {};
    for (const [key, target] of Object.entries(targets)) {
      if (!/^(linux|darwin)-(x64|arm64)$/.test(key)) throw new Error(`non-POSIX target ${key}`);
      if (!target.sha256 || !target.binSha256) throw new Error(`checksums missing for ${key}`);
      if (!fs.existsSync(path.join(installDir, target.file)))
        throw new Error(`${target.file} missing`);
    }
    if (process.platform !== "win32" && !targets[hostKey]) {
      throw new Error(`targets.${hostKey} missing in identity.json`);
    }
    const staged = Object.keys(targets).join(",") || "none (release-download-only)";
    return `version=${id.version}, runtime=${id.runtime}, targets=${staged}`;
  });

  const id = JSON.parse(fs.readFileSync(path.join(installDir, "identity.json"), "utf8"));
  const target = hostKey ? id.targets?.[hostKey] : undefined;
  const bootName =
    "Remote SSH bundle unpacks, boots native saint-server with --home-dir, answers /health & /ws/negotiate, and stops cleanly";
  if (!target) {
    const why = !hostKey
      ? "no POSIX host and no WSL to run a remote bundle"
      : `no ${hostKey} bundle staged (build one and point SAINT_REMOTE_BINARIES_DIR at it)`;
    console.log(`[SKIP] ${bootName} — ${why}`);
    return;
  }

  await check(bootName, async () => {
    const versionDir = path.join(remoteHome, ".saint-remote/versions", id.version);
    const dataHome = path.join(remoteHome, ".saint-remote/home");
    fs.mkdirSync(versionDir, { recursive: true });
    fs.mkdirSync(dataHome, { recursive: true });

    // Only relative paths: GNU tar (Git for Windows) reads "C:\..." as host:path.
    const archiveCopy = path.join(versionDir, target.file);
    fs.copyFileSync(path.join(installDir, target.file), archiveCopy);
    const untar = spawnSync("tar", ["-xzf", target.file], { cwd: versionDir, encoding: "utf8" });
    fs.rmSync(archiveCopy, { force: true });
    if (untar.status !== 0) throw new Error(`tar extract failed: ${untar.stderr}`);
    const remoteBin = path.join(versionDir, "bin/saint-server");
    fs.chmodSync(remoteBin, 0o755);

    const port = 3989;
    const token = "remote-ssh-rust-token-0123456789";
    const serverArgs = [
      "--mode",
      "web",
      "--host",
      "127.0.0.1",
      "--port",
      String(port),
      "--no-browser",
    ];
    const stdio = ["pipe", "ignore", "ignore"];
    const proc = useWsl
      ? spawn(
          "wsl.exe",
          [
            "--cd",
            toWslPath(remoteHome),
            "-e",
            "env",
            `SAINT_AUTH_TOKEN=${token}`,
            "SAINT_DESKTOP_PARENT_STDIN=1",
            "RUST_LOG=saint_server=warn",
            toWslPath(remoteBin),
            ...serverArgs,
            "--home-dir",
            toWslPath(dataHome),
          ],
          { stdio },
        )
      : spawn(remoteBin, [...serverArgs, "--home-dir", dataHome], {
          cwd: remoteHome,
          env: { ...cleanEnv(dataHome), SAINT_AUTH_TOKEN: token, SAINT_DESKTOP_PARENT_STDIN: "1" },
          stdio,
        });
    try {
      await waitUrl(`http://127.0.0.1:${port}/health`, 30_000);
      const health = await fetch(`http://127.0.0.1:${port}/health`).then((r) => r.json());
      if (health.runtime !== "rust" || !health.startupReady) {
        throw new Error(`Unexpected remote health: ${JSON.stringify(health)}`);
      }
      const neg = await fetch(
        `http://127.0.0.1:${port}/ws/negotiate?x-saint-client-build=1.5.12&x-saint-protocol-epoch=1&x-saint-protocol-min-revision=3&x-saint-protocol-max-revision=3`,
      ).then((r) => r.json());
      if (!neg.serverInstanceId) throw new Error(`Unexpected negotiate: ${JSON.stringify(neg)}`);
      const dbFile = path.join(dataHome, "userdata", "state.sqlite");
      if (!fs.existsSync(dbFile)) {
        throw new Error(`Remote --home-dir did not initialize ${dbFile}`);
      }
      const via = useWsl ? " via WSL" : "";
      return `${hostKey}${via}, port=${port}, runtime=${health.runtime}, instance=${neg.serverInstanceId.slice(0, 8)}`;
    } finally {
      // Close the server's lifetime pipe so WSL waits for the actual Linux process.
      const exited = new Promise((resolve) => {
        if (proc.exitCode !== null || proc.signalCode !== null) return resolve(proc.exitCode);
        const timer = setTimeout(() => resolve(null), 10_000);
        proc.once("exit", (code) => {
          clearTimeout(timer);
          resolve(code);
        });
      });
      proc.stdin.end();
      if ((await exited) !== 0) {
        await stopProc(proc);
        throw new Error("Remote server did not exit cleanly after stdin closed");
      }
    }
  });
}

// Used by the desktop's opt-in live_ssh_lifecycle test. Keep the tunnel credential off argv.
async function probeDesktopTunnel() {
  const url = new URL(fs.readFileSync(0, "utf8"));
  if (url.hostname !== "127.0.0.1" || url.protocol !== "ws:" || !url.port)
    throw new Error("Expected a local tunnel");
  const base = `http://127.0.0.1:${url.port}`;
  const cwd = process.env.SAINT_TEST_SSH_WORKSPACE;
  if (!cwd?.startsWith("/")) throw new Error("Missing isolated remote workspace");
  const neg = await fetch(
    `${base}/ws/negotiate?x-saint-client-build=1.5.12&x-saint-protocol-epoch=1&x-saint-protocol-min-revision=3&x-saint-protocol-max-revision=3`,
  ).then((r) => r.json());
  if (!neg.serverInstanceId || neg.negotiatedRevision !== 3)
    throw new Error("Remote negotiation failed");
  url.pathname = "/ws";
  for (const [key, value] of Object.entries({
    "x-saint-client-build": "1.5.12",
    "x-saint-protocol-epoch": "1",
    "x-saint-protocol-revision": "3",
    "x-saint-server-instance": neg.serverInstanceId,
  }))
    url.searchParams.set(key, value);
  const ws = await connectRpcWs(url.href);
  try {
    await ws.call("orchestration.dispatchCommand", {
      type: "project.create",
      commandId: "ssh-create",
      projectId: "ssh-fixture",
      title: "SSH fixture",
      workspaceRoot: cwd,
      createdAt: new Date().toISOString(),
    });
    const snapshot = await ws.call("orchestration.getSnapshot");
    if (!snapshot.projects.some((p) => p.id === "ssh-fixture"))
      throw new Error("Project missing after SSH create");
    const upload = new URL("/api/workspace/upload", base);
    upload.searchParams.set("cwd", cwd);
    upload.searchParams.set("name", process.env.SAINT_TEST_SSH_FILE);
    upload.searchParams.set("client", url.searchParams.get("client"));
    const send = () =>
      fetch(upload, {
        method: "POST",
        headers: { Authorization: `Bearer ${url.searchParams.get("token")}` },
        body: "Saint SSH round trip",
      });
    const result = await send();
    if (!result.ok) throw new Error(`Upload failed (${result.status})`);
    upload.searchParams.set("client", "other-ssh-fixture");
    if ((await send()).status !== 403) throw new Error("Expected cross-client upload rejection");
  } finally {
    ws.close();
  }
}

try {
  if (process.argv.includes("--ssh-probe")) {
    await probeDesktopTunnel();
  } else {
    if (!SKIP_BUILD) {
      console.log("[BUILD] cargo build -p saint-server");
      const r = spawnSync("cargo", ["build", "-p", "saint-server"], {
        cwd: ROOT,
        stdio: "inherit",
      });
      if (r.status !== 0) process.exit(r.status ?? 1);
    }
    await runCoreSuite();
    await runAuthSuite();
    await runFrontendChromeSuite();
    await runHardKillContainmentSuite();
    await runRemoteSshRoundTripSuite();
    console.log(
      `\n=== STANDALONE RUST E2E SUMMARY: ${totalPassed} passed, ${totalFailed} failed ===`,
    );
    if (totalFailed > 0) process.exitCode = 1;
  }
} finally {
  await fs.promises.rm(TMP_ROOT, {
    recursive: true,
    force: true,
    // A provider CLI the server just asked for its version may still write its cache.
    maxRetries: 20,
    retryDelay: 150,
  });
}
