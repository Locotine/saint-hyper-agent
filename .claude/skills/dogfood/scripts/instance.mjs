// Starts an isolated Saint for dogfooding: server, headless Chromium and a disposable repository.
// Usage: node instance.mjs <folder> <server-port> <browser-debug-port> [server-binary]
// Stop: create <folder>/stop. Kill and restart only the server: create <folder>/restart.
import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import { createRequire } from "node:module";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../../../..");
const [folder, port, debugPort, binary] = process.argv.slice(2);
if (!folder || !port || !debugPort) {
  console.error("Usage: node instance.mjs <folder> <server-port> <browser-debug-port> [binary]");
  process.exit(2);
}
const exe = process.platform === "win32" ? ".exe" : "";
const dir = path.resolve(folder);
const home = path.join(dir, "home");
const repo = path.join(dir, "repo");
const flag = (name) => path.join(dir, name);
if (path.resolve(home) === path.join(os.homedir(), ".saint")) throw new Error("Not the real home");
fs.mkdirSync(home, { recursive: true });
for (const name of ["stop", "restart"]) fs.rmSync(flag(name), { force: true });

if (!fs.existsSync(repo)) {
  fs.mkdirSync(repo);
  const git = (...args) => execFileSync("git", args, { cwd: repo, stdio: "ignore" });
  git("init", "-b", "main");
  git("config", "user.email", "qc@example.invalid");
  git("config", "user.name", "QC");
  fs.writeFileSync(path.join(repo, "README.md"), "# QC demo\n");
  fs.writeFileSync(
    path.join(repo, "math.ts"),
    "export const add = (a: number, b: number) => a - b;\n",
  );
  git("add", ".");
  git("commit", "-m", "initial");
}

// A copy, so that the next build can replace the original on Windows.
const server = path.join(dir, `saint-server${exe}`);
fs.copyFileSync(binary ?? path.join(root, "target", "debug", `saint-server${exe}`), server);

const env = Object.fromEntries(
  Object.entries(process.env).filter(([key]) => !/^(SAINT_|CLAUDE|ANTHROPIC_)/.test(key)),
);
Object.assign(env, {
  // The accounts signed in on this computer; everything else lives in the isolated home.
  CLAUDE_CONFIG_DIR: path.join(os.homedir(), ".claude"),
  CODEX_HOME: path.join(os.homedir(), ".codex"),
  HOME: home,
  USERPROFILE: home,
  SAINT_HOME: home,
  SAINT_STATE_DIR: home,
  SAINT_NO_BROWSER: "1",
  SAINT_DESKTOP_PARENT_STDIN: "1",
  RUST_LOG: "saint_server=info",
});

let running;
function startServer() {
  const log = fs.openSync(flag("server.log"), "a");
  const args = ["--no-browser", "--host", "127.0.0.1", "--port", port];
  args.push("--static-dir", path.join(root, "apps", "web", "dist"));
  running = spawn(server, args, { cwd: home, env, stdio: ["pipe", log, log] });
  running.on("exit", (code) => console.log(`server exited: ${code}`));
}
startServer();

const { chromium } = createRequire(path.join(root, "apps/web/package.json"))("playwright");
// A profile on disk: the user of a dogfood run keeps storage and open pages between scripts.
const browser = await chromium.launchPersistentContext(path.join(dir, "profile"), {
  args: [`--remote-debugging-port=${debugPort}`],
  permissions: ["clipboard-read", "clipboard-write"],
  viewport: { width: 1280, height: 800 },
});
console.log(JSON.stringify({ url: `http://127.0.0.1:${port}`, debugPort, home, repo }));

setInterval(async () => {
  if (fs.existsSync(flag("restart"))) {
    fs.rmSync(flag("restart"));
    running.once("exit", startServer);
    running.kill("SIGKILL");
  }
  if (fs.existsSync(flag("stop"))) {
    fs.rmSync(flag("stop"));
    await browser.close();
    running.once("exit", () => process.exit(0));
    running.stdin.end();
    setTimeout(() => process.exit(1), 8000);
  }
}, 300);
