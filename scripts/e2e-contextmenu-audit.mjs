#!/usr/bin/env node
// FILE: e2e-contextmenu-audit.mjs
// Purpose: Real browser (Chrome CDP) right-click (contextmenu) verification against
//          live standalone native Rust saint-server + apps/web/dist on:
//          1) Open thread tab in top tab bar
//          2) Explorer file & folder rows in Right Dock -> Files
//          3) Sidebar thread row

import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const BIN = path.join(ROOT, "target/debug/saint-server");
const STATIC_DIR = path.join(ROOT, "apps/web/dist");
const SHOT_DIR =
  "/home/nambui/.gemini/antigravity-cli/brain/002be1c9-4c6a-4db7-81ed-b4b5d1b58a38/ctx-shots";
const TMP_ROOT = fs.mkdtempSync(path.join(os.tmpdir(), "saint-ctx-audit-"));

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
  fs.mkdirSync(path.join(dir, "src"), { recursive: true });
  execFileSync("git", ["init", "-b", "main"], { cwd: dir, stdio: "ignore" });
  execFileSync("git", ["config", "user.email", "ctx@saint.local"], { cwd: dir, stdio: "ignore" });
  execFileSync("git", ["config", "user.name", "Saint Ctx"], { cwd: dir, stdio: "ignore" });
  fs.writeFileSync(path.join(dir, "README.md"), "# Context Menu Test\n");
  fs.writeFileSync(path.join(dir, "src/index.ts"), "export const ok = true;\n");
  execFileSync("git", ["add", "."], { cwd: dir, stdio: "ignore" });
  execFileSync("git", ["commit", "-m", "init"], { cwd: dir, stdio: "ignore" });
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
const port = 3997;
const cdpPort = 9247;
const base = `http://127.0.0.1:${port}`;
fs.mkdirSync(home, { recursive: true });
fs.mkdirSync(profile, { recursive: true });
fs.mkdirSync(SHOT_DIR, { recursive: true });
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
const errors = [];
const warns = [];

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
    commandId: "ctx-p1",
    projectId: "p-1",
    title: "ctx-repo",
    workspaceRoot: repo,
  });
  await ws.call("orchestration.dispatchCommand", {
    type: "thread.create",
    commandId: "ctx-t1",
    threadId: "t-1",
    projectId: "p-1",
    title: "Tab Context Test",
    modelSelection: { provider: "claudeAgent", model: "default", options: { effort: "low" } },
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
  const shot = async (name) => {
    const s = await send("Page.captureScreenshot", { format: "png" });
    fs.writeFileSync(path.join(SHOT_DIR, name), Buffer.from(s.data, "base64"));
  };
  const rightClickAt = async (x, y) => {
    await send("Input.dispatchMouseEvent", { type: "mouseMoved", x, y, button: "none" });
    await send("Input.dispatchMouseEvent", {
      type: "mousePressed",
      x,
      y,
      button: "right",
      buttons: 2,
      clickCount: 1,
    });
    await send("Input.dispatchMouseEvent", {
      type: "mouseReleased",
      x,
      y,
      button: "right",
      buttons: 0,
      clickCount: 1,
    });
    await evalJs(`(() => {
      const el = document.elementFromPoint(${x}, ${y});
      if (el) el.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: ${x}, clientY: ${y}, button: 2 }));
    })()`);
    await sleep(450);
  };
  const esc = async () => {
    await send("Input.dispatchKeyEvent", { type: "keyDown", key: "Escape", code: "Escape" });
    await send("Input.dispatchKeyEvent", { type: "keyUp", key: "Escape", code: "Escape" });
    await sleep(250);
  };
  const readOpenMenuItems = async () =>
    JSON.parse(
      await evalJs(`JSON.stringify((() => {
        const items = [...document.querySelectorAll("[role='menuitem'], [role='menu'] button, [data-slot='context-menu-item'], [data-base-ui-portal] button, body > div:last-child button")];
        return [...new Set(items
          .filter((el) => { const r = el.getBoundingClientRect(); return r.width > 40 && r.height > 14 && r.height < 60; })
          .map((el) => (el.textContent || "").trim())
          .filter(Boolean))];
      })())`),
    );

  await send("Runtime.enable");
  await send("Page.enable");
  await send("Page.navigate", { url: `${base}/t-1` });
  await sleep(3000);
  for (let i = 0; i < 4; i++) {
    await evalJs(
      `(() => { for (const b of document.querySelectorAll("button")) { const t = b.textContent?.trim(); if (t === "Not now" || t === "Skip tour") { b.click(); return true; } } return false; })()`,
    );
    await esc();
  }

  let passed = 0;
  let failed = 0;

  // 1. Right-click on open thread tab in top tab bar (y < 60)
  const tabRect = JSON.parse(
    await evalJs(`JSON.stringify((() => {
      const els = [...document.querySelectorAll("span, button, a")];
      const hit = els.find((e) => {
        const r = e.getBoundingClientRect();
        return e.childElementCount === 0 && r.top < 60 && r.width > 40 && r.height > 10 && (e.textContent || "").trim() === "Tab Context Test";
      });
      if (!hit) return null;
      const r = hit.getBoundingClientRect();
      return { x: Math.round(r.left + r.width / 2), y: Math.round(r.top + r.height / 2) };
    })())`),
  );
  if (!tabRect) {
    console.error("[FAIL] Top tab bar: could not locate open thread tab");
    failed++;
  } else {
    await rightClickAt(tabRect.x, tabRect.y);
    const items = await readOpenMenuItems();
    await shot("01-tab-context-menu.png");
    if (items.length === 0) {
      console.error("[FAIL] Top tab bar right-click: no context menu appeared");
      failed++;
    } else {
      console.log(
        `[PASS] Top tab bar right-click: ${items.length} menu items -> ${items.join(" | ")}`,
      );
      passed++;
    }
    await esc();
  }

  // 2. Open Right Dock -> Files (Explorer), then right-click on file README.md and folder src
  await evalJs(`(() => {
    const btns = [...document.querySelectorAll("button")];
    const filesBtn = btns.find((b) => {
      const t = (b.textContent || "").trim();
      const aria = (b.getAttribute("aria-label") || "").toLowerCase();
      return t === "Files" || aria.includes("right dock") || aria.includes("explorer") || aria.includes("files");
    });
    if (filesBtn) filesBtn.click();
  })()`);
  await sleep(1200);
  // Click "Files" tab inside dock if visible
  await evalJs(`(() => {
    const btns = [...document.querySelectorAll("button, [role='tab']")];
    const f = btns.find((b) => (b.textContent || "").trim() === "Files" && b.getBoundingClientRect().width > 0);
    if (f) f.click();
  })()`);
  await sleep(1200);

  for (const [targetName, shotName] of [
    ["README.md", "02-explorer-file-context-menu.png"],
    ["src", "03-explorer-folder-context-menu.png"],
  ]) {
    const rect = JSON.parse(
      await evalJs(`JSON.stringify((() => {
        const els = [...document.querySelectorAll("button, div, span, li")];
        const hit = els.find((e) => {
          const r = e.getBoundingClientRect();
          return r.left > 700 && r.width > 15 && r.height > 10 && r.height < 45 && (e.textContent || "").trim() === ${JSON.stringify(targetName)};
        });
        if (!hit) return null;
        const r = hit.getBoundingClientRect();
        return { x: Math.round(r.left + r.width / 2), y: Math.round(r.top + r.height / 2) };
      })())`),
    );
    if (!rect) {
      console.error(`[FAIL] Explorer "${targetName}": row not found in Right Dock`);
      await shot(shotName);
      failed++;
    } else {
      await rightClickAt(rect.x, rect.y);
      const items = await readOpenMenuItems();
      await shot(shotName);
      if (items.length === 0) {
        console.error(`[FAIL] Explorer "${targetName}" right-click: no context menu appeared`);
        failed++;
      } else {
        console.log(
          `[PASS] Explorer "${targetName}" right-click: ${items.length} menu items -> ${items.join(" | ")}`,
        );
        passed++;
      }
      await esc();
    }
  }

  // 3. Right-click on Sidebar thread row
  const sideRect = JSON.parse(
    await evalJs(`JSON.stringify((() => {
      const els = [...document.querySelectorAll("button, a, div, span")];
      const hit = els.find((e) => {
        const r = e.getBoundingClientRect();
        return r.left < 320 && r.top > 80 && r.width > 40 && r.height > 12 && (e.textContent || "").trim() === "Tab Context Test";
      });
      if (!hit) return null;
      const r = hit.getBoundingClientRect();
      return { x: Math.round(r.left + r.width / 2), y: Math.round(r.top + r.height / 2) };
    })())`),
  );
  if (sideRect) {
    await rightClickAt(sideRect.x, sideRect.y);
    const items = await readOpenMenuItems();
    await shot("04-sidebar-thread-context-menu.png");
    if (items.length === 0) {
      console.error("[FAIL] Sidebar thread right-click: no context menu appeared");
      failed++;
    } else {
      console.log(
        `[PASS] Sidebar thread right-click: ${items.length} menu items -> ${items.join(" | ")}`,
      );
      passed++;
    }
    await esc();
  }

  cdp.close();
  console.log(
    `\n=== CONTEXT MENU AUDIT: ${passed} passed, ${failed} failed, errors=${errors.length}, warns=${warns.length} ===`,
  );
  if (errors.length) console.error("Errors:", errors);
  if (failed > 0 || errors.length > 0) process.exit(1);
} finally {
  await stopProc(chrome);
  await stopProc(server);
  fs.rmSync(TMP_ROOT, { recursive: true, force: true });
}
