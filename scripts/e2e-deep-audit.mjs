#!/usr/bin/env node
// FILE: e2e-deep-audit.mjs
// Purpose: Deep interactive Ralph-loop audit against the live standalone native Rust
//          saint-server + apps/web/dist via Chrome CDP.
//          Spies on every WS RPC frame to catch silent Effect-Schema decode failures
//          (retry storms), RPC Failure exits, HTTP >= 400 responses, console errors/warnings,
//          uncaught exceptions, and broken UI states across ALL routes, sub-tabs, and docks.

import { execFileSync, spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const BIN = path.join(ROOT, "target/debug/saint-server");
const STATIC_DIR = path.join(ROOT, "apps/web/dist");
const TMP_ROOT = fs.mkdtempSync(path.join(os.tmpdir(), "saint-deep-audit-"));

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function waitUrl(url, timeoutMs = 20000) {
  const end = Date.now() + timeoutMs;
  while (Date.now() < end) {
    try {
      const r = await fetch(url);
      if (r.ok) return r;
    } catch {}
    await sleep(150);
  }
  throw new Error(`Timeout waiting for ${url}`);
}

async function connectRpcWs(url) {
  const ws = new WebSocket(url);
  await new Promise((res, rej) => {
    ws.addEventListener("open", res);
    ws.addEventListener("error", rej);
  });
  let nextId = 1;
  const pending = new Map();
  ws.addEventListener("message", (ev) => {
    const f = JSON.parse(String(ev.data));
    if (f._tag === "Exit" && pending.has(f.requestId)) {
      const p = pending.get(f.requestId);
      pending.delete(f.requestId);
      if (f.exit._tag === "Success") p.res(f.exit.value);
      else p.rej(new Error(JSON.stringify(f.exit)));
    }
  });
  return {
    call(tag, payload = {}) {
      const id = String(nextId++);
      return new Promise((res, rej) => {
        pending.set(id, { res, rej });
        ws.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
      });
    },
    close: () => ws.close(),
  };
}

function initGitRepo(dir) {
  fs.mkdirSync(dir, { recursive: true });
  execFileSync("git", ["init", "-b", "main"], { cwd: dir, stdio: "ignore" });
  execFileSync("git", ["config", "user.email", "audit@saint.local"], { cwd: dir, stdio: "ignore" });
  execFileSync("git", ["config", "user.name", "Saint Audit"], { cwd: dir, stdio: "ignore" });
  fs.writeFileSync(path.join(dir, "README.md"), "# Deep Audit Repo\n\nHello from Saint Rust!\n");
  fs.writeFileSync(path.join(dir, "app.ts"), "export const answer = 42;\n");
  execFileSync("git", ["add", "."], { cwd: dir, stdio: "ignore" });
  execFileSync("git", ["commit", "-m", "init"], { cwd: dir, stdio: "ignore" });
  // Leave an unstaged modification + secret file for Git Diff & Cyber Security
  fs.writeFileSync(
    path.join(dir, "app.ts"),
    "export const answer = 43;\nexport const ok = true;\n",
  );
  fs.writeFileSync(path.join(dir, ".env"), "AWS_KEY=AKIAIOSFODNN7EXAMPLE\n");
}

async function stopProc(p) {
  if (!p || p.killed) return;
  p.kill("SIGTERM");
  await sleep(300);
  if (!p.killed) p.kill("SIGKILL");
}

const home = path.join(TMP_ROOT, "home");
const repo = path.join(TMP_ROOT, "repo");
const profile = path.join(TMP_ROOT, "chrome");
const port = 3993;
const cdpPort = 9241;
const base = `http://127.0.0.1:${port}`;
fs.mkdirSync(home, { recursive: true });
fs.mkdirSync(profile, { recursive: true });
initGitRepo(repo);

const env = { ...process.env };
delete env.SAINT_AUTH_TOKEN;
delete env.SAINT_RUST_UPSTREAM_URL;
// Chats, hubs and Studio live in the user's Documents folder, wherever SAINT_HOME points.
env.HOME = home;
env.USERPROFILE = home;
env.SAINT_HOME = home;
env.SAINT_STATE_DIR = home;
env.SAINT_NO_BROWSER = "1";
env.RUST_LOG = "saint_server=warn";

const server = spawn(
  BIN,
  ["--no-browser", "--host", "127.0.0.1", "--port", String(port), "--static-dir", STATIC_DIR],
  { cwd: ROOT, env, stdio: "pipe" },
);
const serverStderr = [];
server.stderr.on("data", (d) => serverStderr.push(String(d)));

let chrome = null;
const bugs = [];
const rpcTagById = new Map();
const rpcCallCounts = new Map();
const rpcFailures = [];
const httpErrors = [];
const consoleErrors = [];
const consoleWarns = [];
let wsCloses = 0;

function recordBug(area, detail) {
  bugs.push({ area, detail });
  console.error(`[BUG] ${area}: ${detail}`);
}

try {
  await waitUrl(`${base}/health`);
  const neg = await fetch(
    `${base}/ws/negotiate?x-saint-client-build=1.5.12&x-saint-protocol-epoch=1&x-saint-protocol-min-revision=3&x-saint-protocol-max-revision=3`,
  ).then((r) => r.json());
  const ws = await connectRpcWs(
    `ws://127.0.0.1:${port}/ws?x-saint-client-build=1.5.12&x-saint-protocol-epoch=1&x-saint-protocol-revision=3&x-saint-server-instance=${neg.serverInstanceId}`,
  );

  // Seed rich data
  await ws.call("orchestration.dispatchCommand", {
    type: "project.create",
    commandId: "c1",
    projectId: "p-1",
    title: "audit-repo",
    workspaceRoot: repo,
  });
  await ws.call("orchestration.dispatchCommand", {
    type: "thread.create",
    commandId: "c2",
    threadId: "t-1",
    projectId: "p-1",
    title: "Audit Thread",
    modelSelection: { provider: "claudeAgent", model: "default", options: { effort: "low" } },
  });
  await ws.call("orchestration.dispatchCommand", {
    type: "project.create",
    commandId: "c3",
    projectId: "h-1",
    title: "audit-hub",
    workspaceRoot: "",
    kind: "group",
  });
  await ws.call("projectAgent.configure", {
    projectId: "h-1",
    coordinatorName: "Audit Coordinator",
    coordinatorModelSelection: {
      provider: "codex",
      model: "gpt-5.4",
      options: { reasoningEffort: "medium" },
    },
    goal: "Audit everything deeply",
  });
  await ws.call("todo.create", { title: "Audit Task One", priority: "high" });
  const auto = await ws.call("automation.create", {
    projectId: "p-1",
    name: "Audit Automation",
    prompt: "Check audit",
    schedule: { type: "manual" },
    modelSelection: { provider: "codex", model: "gpt-5.4", options: { reasoningEffort: "low" } },
  });
  await ws.call("flow.saveSpec", {
    projectId: "p-1",
    yaml: "version: flow-v1\nname: audit-flow\nnodes:\n  - id: a\n    role: Dev\n    prompt: Do\nedges: []\n",
  });
  const sec = await ws.call("cyberSecurity.start", {
    projectId: "p-1",
    modelSelection: {
      provider: "claudeAgent",
      model: "claude-opus-4-8",
      options: { effort: "auto" },
    },
    steps: ["scanner:gitleaks"],
  });
  ws.close();

  const chromeBin = ["/usr/bin/google-chrome", "/usr/bin/chromium"].find((p) => fs.existsSync(p));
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

  let cid = 1;
  const pending = new Map();
  let currentContext = "boot";
  const reqUrls = new Map();

  cdp.addEventListener("message", (ev) => {
    const m = JSON.parse(String(ev.data));
    if (m.id && pending.has(m.id)) {
      const p = pending.get(m.id);
      pending.delete(m.id);
      if (m.error) p.rej(new Error(JSON.stringify(m.error)));
      else p.res(m.result);
      return;
    }
    if (m.method === "Network.requestWillBeSent") {
      reqUrls.set(m.params.requestId, m.params.request.url);
    } else if (m.method === "Network.responseReceived") {
      const st = m.params.response.status;
      const url = m.params.response.url;
      if (st >= 400 && !url.includes("favicon")) {
        httpErrors.push({ ctx: currentContext, status: st, url });
      }
    } else if (m.method === "Network.webSocketFrameSent") {
      try {
        const f = JSON.parse(m.params.response.payloadData);
        if (f._tag === "Request" && f.tag) {
          rpcTagById.set(`${m.params.requestId}:${f.id}`, f.tag);
          rpcCallCounts.set(f.tag, (rpcCallCounts.get(f.tag) ?? 0) + 1);
        }
      } catch {}
    } else if (m.method === "Network.webSocketFrameReceived") {
      try {
        const f = JSON.parse(m.params.response.payloadData);
        if (f._tag === "Exit" && f.exit?._tag === "Failure") {
          const tag = rpcTagById.get(`${m.params.requestId}:${f.requestId}`) ?? `id:${f.requestId}`;
          rpcFailures.push({
            ctx: currentContext,
            tag,
            cause: JSON.stringify(f.exit.cause).slice(0, 260),
          });
        }
      } catch {}
    } else if (m.method === "Network.webSocketClosed") {
      wsCloses += 1;
    } else if (m.method === "Runtime.consoleAPICalled") {
      const txt = (m.params.args ?? []).map((a) => a.value ?? a.description ?? a.type).join(" ");
      if (m.params.type === "error")
        consoleErrors.push({ ctx: currentContext, txt: txt.slice(0, 300) });
      if (m.params.type === "warning")
        consoleWarns.push({ ctx: currentContext, txt: txt.slice(0, 300) });
    } else if (m.method === "Runtime.exceptionThrown") {
      consoleErrors.push({
        ctx: currentContext,
        txt: (
          m.params.exceptionDetails.exception?.description ?? m.params.exceptionDetails.text
        ).slice(0, 300),
      });
    }
  });

  const send = (method, params = {}) =>
    new Promise((res, rej) => {
      const id = cid++;
      pending.set(id, { res, rej });
      cdp.send(JSON.stringify({ id, method, params }));
    });
  const evalJs = async (expression) => {
    const r = await send("Runtime.evaluate", { expression, returnByValue: true });
    return r.result?.value;
  };
  const clickText = async (text) =>
    evalJs(`(() => {
      const els = [...document.querySelectorAll("button, a, [role='tab'], [role='menuitem'], [role='button']")];
      const hit = els.find((e) => {
        const t = (e.textContent || "").trim();
        const r = e.getBoundingClientRect();
        return r.width > 0 && r.height > 0 && (t === ${JSON.stringify(text)} || t.startsWith(${JSON.stringify(text)}));
      });
      if (hit) { hit.click(); return true; }
      return false;
    })()`);

  const dismissModals = async () => {
    for (let i = 0; i < 3; i++) {
      await evalJs(`(() => {
        for (const b of document.querySelectorAll("button")) {
          const t = b.textContent?.trim();
          if (t === "Not now" || t === "Skip tour") { b.click(); return true; }
        }
        return false;
      })()`);
      await send("Input.dispatchKeyEvent", { type: "keyDown", key: "Escape", code: "Escape" });
      await send("Input.dispatchKeyEvent", { type: "keyUp", key: "Escape", code: "Escape" });
      await sleep(150);
    }
  };

  const checkVisibleErrors = async (ctx) => {
    const text = (await evalJs("document.body.innerText")) || "";
    const patterns = [
      /something went wrong/i,
      /unhandled error/i,
      /application error/i,
      /cannot read properties/i,
      /failed to load [a-z ]+/i,
      /rpcclientdefect/i,
      /method_not_found/i,
      /unsupported .* rpc/i,
      /loading conversation/i,
      /loading automations/i,
    ];
    for (const re of patterns) {
      const m = text.match(re);
      if (m) recordBug(ctx, `Visible error/stuck state: "${m[0]}"`);
    }
    return text;
  };

  const nav = async (route, ctx, waitMs = 2200) => {
    currentContext = ctx;
    await send("Page.navigate", { url: `${base}${route}` });
    await sleep(waitMs);
    await dismissModals();
    return checkVisibleErrors(ctx);
  };

  await send("Runtime.enable");
  await send("Network.enable");
  await send("Page.enable");

  // 1. Home
  await nav("/", "home", 3000);

  // 2. Chat thread + Right Dock interactions (Files, Terminal, Changes, Side chats)
  await nav("/t-1", "chat:/t-1", 2500);
  // Open Right Dock toggle buttons in top-right (Files / Terminal / Changes / Editor)
  for (const label of ["Files", "Terminal", "Changes", "Browser", "Side chats"]) {
    currentContext = `chat:dock:${label}`;
    const clicked = await clickText(label);
    await sleep(1200);
    if (clicked) {
      const txt = await checkVisibleErrors(currentContext);
      console.log(`[INFO] Clicked dock "${label}" (textLen=${txt.length})`);
      if (label === "Files") {
        const openedReadme = await clickText("README.md");
        await sleep(1000);
        if (openedReadme) {
          const t2 = await checkVisibleErrors("chat:dock:Files:README.md");
          if (!t2.includes("Deep Audit Repo")) {
            recordBug("chat:dock:Files:README.md", "Clicked README.md but content did not appear");
          } else {
            console.log("[PASS] Opened README.md in real editor from Explorer!");
          }
        }
      }
      if (label === "Changes") {
        if (!txt.includes("app.ts")) {
          console.log("[WARN] Changes panel did not display unstaged app.ts yet");
        } else {
          console.log("[PASS] Changes panel displayed unstaged app.ts!");
        }
      }
    }
  }

  // 3. Settings — click EVERY sub-tab!
  await nav("/settings", "settings:General", 2500);
  const settingsTabs = [
    "Profile",
    "Appearance",
    "Notifications",
    "Chat behavior",
    "Keybindings",
    "Usage & limits",
    "AppSnap",
    "Computer use",
    "Connectors",
    "MCP connections",
    "Agent providers",
    "Models & writing",
    "Agent skills",
    "Managed worktrees",
    "System tools",
    "Remote hosts",
  ];
  for (const tab of settingsTabs) {
    currentContext = `settings:${tab}`;
    const ok = await clickText(tab);
    await sleep(900);
    if (ok) {
      await checkVisibleErrors(currentContext);
      console.log(`[INFO] Settings tab "${tab}" visited`);
    }
  }

  // 4. Automations + detail view
  const autoTxt = await nav("/automations", "automations:list", 2200);
  if (!autoTxt.includes("Audit Automation"))
    recordBug("automations:list", "Missing Audit Automation");
  await nav(`/automations/${encodeURIComponent(auto.id)}`, "automations:detail", 2200);

  // 5. Cyber Security + project detail view (check findings!)
  await nav("/cyber-security", "cyber-security:index", 2000);
  const secTxt = await nav("/cyber-security/p-1", "cyber-security:p-1", 2500);
  console.log(
    `[INFO] cyber-security/p-1 len=${secTxt.length} hasFindings=${secTxt.includes(".env") || secTxt.includes("AKIA") || secTxt.includes("secret")}`,
  );

  // 6. Flows + template tabs + saved spec
  await nav("/flows", "flows:index", 2200);
  await clickText("Bugfix");
  await sleep(600);
  await clickText("flows/audit-flow.yaml");
  await sleep(1000);
  await checkVisibleErrors("flows:spec");

  // 7. Tasks + Kanban + project Kanban
  await nav("/tasks", "tasks:index", 2000);
  await nav("/kanban", "kanban:index", 2000);
  await nav("/kanban/p-1", "kanban:p-1", 2000);

  // 8. Hubs + coordinator panel sections
  await nav("/hubs", "hubs:index", 2500);
  for (const secName of ["Pull requests", "Automations", "Context"]) {
    currentContext = `hubs:${secName}`;
    await clickText(secName);
    await sleep(700);
    await checkVisibleErrors(currentContext);
  }

  // 9. Pull Requests + tabs
  await nav("/pull-requests", "pull-requests:index", 2500);
  await clickText("PRs");
  await sleep(600);
  await clickText("Issues");
  await sleep(600);
  await checkVisibleErrors("pull-requests:tabs");

  // 10. Inbox, Plugins, Host Economy
  await nav("/inbox", "inbox", 2000);
  await nav("/plugins", "plugins", 2000);
  await nav("/host-economy", "host-economy", 2000);

  // Wait 2s to catch any trailing async retries
  await sleep(2000);
  cdp.close();

  // Analyze results
  console.log("\n=== DEEP AUDIT SUMMARY ===");
  console.log(`Visible/DOM bugs: ${bugs.length}`);
  console.log(`WS RPC Failure exits: ${rpcFailures.length}`);
  for (const f of rpcFailures) console.log(`  [RPC FAIL] (${f.ctx}) ${f.tag} -> ${f.cause}`);
  console.log(`HTTP >= 400 errors: ${httpErrors.length}`);
  for (const e of httpErrors) console.log(`  [HTTP ${e.status}] (${e.ctx}) ${e.url}`);
  console.log(`Console/page errors: ${consoleErrors.length}`);
  for (const e of consoleErrors) console.log(`  [CONSOLE ERR] (${e.ctx}) ${e.txt}`);
  console.log(`Console warnings: ${consoleWarns.length}`);
  for (const w of consoleWarns) console.log(`  [CONSOLE WARN] (${w.ctx}) ${w.txt}`);
  console.log(`Unexpected WS closes: ${wsCloses}`);
  const hotRpcs = [...rpcCallCounts.entries()]
    .filter(([, count]) => count >= 20)
    .sort((a, b) => b[1] - a[1]);
  console.log(`High-frequency RPCs (>=20 calls, check for decode retry storms): ${hotRpcs.length}`);
  for (const [tag, count] of hotRpcs) console.log(`  [HOT RPC] ${tag}: ${count} calls`);

  const totalIssues =
    bugs.length + rpcFailures.length + httpErrors.length + consoleErrors.length + wsCloses;
  console.log(`\nTOTAL_ISSUES=${totalIssues}`);
  if (totalIssues > 0) process.exit(1);
} finally {
  await stopProc(chrome);
  await stopProc(server);
  fs.rmSync(TMP_ROOT, { recursive: true, force: true });
}
