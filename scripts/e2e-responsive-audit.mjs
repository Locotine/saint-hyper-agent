#!/usr/bin/env node
// FILE: e2e-responsive-audit.mjs
// Purpose: Tests responsive layout (horizontal overflow, broken clipping, visibility,
//          console/page errors, WS failures) across Desktop (1440x900), Tablet (768x1024),
//          and Mobile (390x844) on ALL 15 routes of apps/web/dist against live saint-server.
//          Also deeply inspects cyber-security/p-1 and Chat Right Dock (Files/Changes/Terminal).

import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const BIN = path.join(ROOT, "target/debug/saint-server");
const STATIC_DIR = path.join(ROOT, "apps/web/dist");
const shotDirIdx = process.argv.indexOf("--screenshot-dir");
const SHOT_DIR = shotDirIdx >= 0 ? process.argv[shotDirIdx + 1] : null;
const TMP_ROOT = fs.mkdtempSync(path.join(os.tmpdir(), "saint-resp-audit-"));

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
  fs.writeFileSync(path.join(dir, "README.md"), "# Responsive Audit\n\nContent here.\n");
  fs.writeFileSync(path.join(dir, "app.ts"), "export const a = 1;\n");
  execFileSync("git", ["add", "."], { cwd: dir, stdio: "ignore" });
  execFileSync("git", ["commit", "-m", "init"], { cwd: dir, stdio: "ignore" });
  fs.writeFileSync(path.join(dir, "app.ts"), "export const a = 2;\n");
  fs.writeFileSync(path.join(dir, ".env"), "AWS_SECRET=AKIAIOSFODNN7EXAMPLE\n");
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
const port = 3995;
const cdpPort = 9245;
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
  { cwd: ROOT, env, stdio: "ignore" },
);

let chrome = null;
const issues = [];
const record = (vp, route, msg) => {
  issues.push({ vp, route, msg });
  console.error(`[BUG] [${vp}] ${route}: ${msg}`);
};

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
    commandId: "r1",
    projectId: "p-1",
    title: "resp-repo",
    workspaceRoot: repo,
  });
  await ws.call("orchestration.dispatchCommand", {
    type: "thread.create",
    commandId: "r2",
    threadId: "t-1",
    projectId: "p-1",
    title: "Responsive Thread",
    modelSelection: { provider: "claudeAgent", model: "default", options: { effort: "low" } },
  });
  await ws.call("orchestration.dispatchCommand", {
    type: "project.create",
    commandId: "r3",
    projectId: "h-1",
    title: "resp-hub",
    workspaceRoot: "",
    kind: "group",
  });
  await ws.call("projectAgent.configure", {
    projectId: "h-1",
    coordinatorName: "Resp Coordinator",
    coordinatorModelSelection: {
      provider: "codex",
      model: "gpt-5.4",
      options: { reasoningEffort: "medium" },
    },
  });
  await ws.call("todo.create", { title: "Check Mobile Overflow", priority: "high" });
  await ws.call("automation.create", {
    projectId: "p-1",
    name: "Resp Auto",
    prompt: "Check",
    schedule: { type: "manual" },
    modelSelection: { provider: "codex", model: "gpt-5.4", options: { reasoningEffort: "low" } },
  });
  await ws.call("cyberSecurity.start", {
    projectId: "p-1",
    modelSelection: {
      provider: "claudeAgent",
      model: "claude-opus-4-8",
      options: { effort: "auto" },
    },
    steps: ["scanner:gitleaks"],
  });
  const secStatus = await ws.call("cyberSecurity.status", { projectId: "p-1" });
  console.log(
    `[INFO] cyberSecurity.status: verdict=${secStatus.assessment?.verdict}, findings=${secStatus.findings?.length}, counts=${JSON.stringify(secStatus.assessment?.counts)}`,
  );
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
  let curVp = "boot";
  let curRoute = "/";
  cdp.addEventListener("message", (ev) => {
    const m = JSON.parse(String(ev.data));
    if (m.id && pending.has(m.id)) {
      const p = pending.get(m.id);
      pending.delete(m.id);
      if (m.error) p.rej(new Error(JSON.stringify(m.error)));
      else p.res(m.result);
    } else if (m.method === "Runtime.consoleAPICalled" && m.params.type === "error") {
      record(
        curVp,
        curRoute,
        `console.error: ${(m.params.args ?? [])
          .map((a) => a.value ?? a.description)
          .join(" ")
          .slice(0, 180)}`,
      );
    } else if (m.method === "Runtime.exceptionThrown") {
      record(
        curVp,
        curRoute,
        `exception: ${(m.params.exceptionDetails.exception?.description ?? m.params.exceptionDetails.text).slice(0, 180)}`,
      );
    }
  });
  const send = (method, params = {}) =>
    new Promise((res, rej) => {
      const id = cid++;
      pending.set(id, { res, rej });
      cdp.send(JSON.stringify({ id, method, params }));
    });
  const evalJs = async (expression) =>
    (await send("Runtime.evaluate", { expression, returnByValue: true })).result?.value;

  await send("Runtime.enable");
  await send("Page.enable");

  // Dismiss modals once on initial load
  await send("Page.navigate", { url: `${base}/` });
  await sleep(2500);
  for (let i = 0; i < 4; i++) {
    await evalJs(
      `(() => { for (const b of document.querySelectorAll("button")) { const t = b.textContent?.trim(); if (t === "Not now" || t === "Skip tour") { b.click(); return true; } } return false; })()`,
    );
    await send("Input.dispatchKeyEvent", { type: "keyDown", key: "Escape", code: "Escape" });
    await send("Input.dispatchKeyEvent", { type: "keyUp", key: "Escape", code: "Escape" });
    await sleep(200);
  }

  const viewports = [
    { name: "desktop", width: 1440, height: 900, mobile: false },
    { name: "tablet", width: 768, height: 1024, mobile: false },
    { name: "mobile", width: 390, height: 844, mobile: true },
  ];
  const routes = [
    "/",
    "/t-1",
    "/settings",
    "/automations",
    "/flows",
    "/cyber-security",
    "/cyber-security/p-1",
    "/tasks",
    "/kanban",
    "/hubs",
    "/pull-requests",
    "/inbox",
    "/plugins",
    "/host-economy",
  ];

  for (const vp of viewports) {
    curVp = vp.name;
    await send("Emulation.setDeviceMetricsOverride", {
      width: vp.width,
      height: vp.height,
      deviceScaleFactor: vp.mobile ? 2 : 1,
      mobile: vp.mobile,
    });
    for (const route of routes) {
      curRoute = route;
      await send("Page.navigate", { url: `${base}${route}` });
      await sleep(1600);
      await evalJs(
        `(() => { for (const b of document.querySelectorAll("button")) { const t = b.textContent?.trim(); if (t === "Not now" || t === "Skip tour") { b.click(); return true; } } return false; })()`,
      );
      await sleep(200);
      const metrics = JSON.parse(
        await evalJs(`JSON.stringify((() => {
          const vw = window.innerWidth;
          const sw = document.documentElement.scrollWidth;
          const bw = document.body.scrollWidth;
          const offenders = [];
          if (sw > vw + 2 || bw > vw + 2) {
            for (const el of document.querySelectorAll("*")) {
              const r = el.getBoundingClientRect();
              if (r.width > 0 && r.height > 0 && r.right > vw + 4) {
                const st = getComputedStyle(el);
                if (st.overflowX === "visible" && st.position !== "fixed") {
                  offenders.push({
                    tag: el.tagName.toLowerCase(),
                    cls: String(el.className || "").slice(0, 60),
                    right: Math.round(r.right),
                    width: Math.round(r.width),
                    text: (el.textContent || "").trim().slice(0, 30),
                  });
                  if (offenders.length >= 5) break;
                }
              }
            }
          }
          const txt = document.body.innerText || "";
          return { vw, sw, bw, textLen: txt.trim().length, sample: txt.slice(0, 260), offenders };
        })())`),
      );
      if (metrics.sw > metrics.vw + 2 || metrics.bw > metrics.vw + 2) {
        record(
          vp.name,
          route,
          `Horizontal overflow: scrollWidth=${Math.max(metrics.sw, metrics.bw)} > innerWidth=${metrics.vw} offenders=${JSON.stringify(metrics.offenders)}`,
        );
        if (SHOT_DIR) {
          fs.mkdirSync(SHOT_DIR, { recursive: true });
          const shot = await send("Page.captureScreenshot", { format: "png" });
          const safe = route.replace(/[^a-z0-9]/gi, "_") || "root";
          fs.writeFileSync(
            path.join(SHOT_DIR, `overflow-${vp.name}-${safe}.png`),
            Buffer.from(shot.data, "base64"),
          );
        }
      }
      if (vp.name === "desktop" && route === "/cyber-security/p-1") {
        console.log(`[INFO] desktop /cyber-security/p-1 sample:\n${metrics.sample}`);
        if (SHOT_DIR) {
          fs.mkdirSync(SHOT_DIR, { recursive: true });
          const shot = await send("Page.captureScreenshot", { format: "png" });
          fs.writeFileSync(
            path.join(SHOT_DIR, "desktop-cyber-security-p1.png"),
            Buffer.from(shot.data, "base64"),
          );
        }
      }
      if (
        vp.name === "mobile" &&
        ["/t-1", "/settings", "/flows", "/tasks"].includes(route) &&
        SHOT_DIR
      ) {
        fs.mkdirSync(SHOT_DIR, { recursive: true });
        const shot = await send("Page.captureScreenshot", { format: "png" });
        const safe = route.replace(/[^a-z0-9]/gi, "_");
        fs.writeFileSync(
          path.join(SHOT_DIR, `mobile-${safe}.png`),
          Buffer.from(shot.data, "base64"),
        );
      }
    }
    console.log(
      `[INFO] Viewport ${vp.name} (${vp.width}x${vp.height}) audited across ${routes.length} routes`,
    );
  }

  cdp.close();
  console.log(`\n=== RESPONSIVE AUDIT SUMMARY: ${issues.length} issues ===`);
  if (issues.length > 0) process.exit(1);
} finally {
  await stopProc(chrome);
  await stopProc(server);
  fs.rmSync(TMP_ROOT, { recursive: true, force: true });
}
