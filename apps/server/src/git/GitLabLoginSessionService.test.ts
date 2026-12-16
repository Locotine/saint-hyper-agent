import { spawn } from "node:child_process";
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";

import { afterEach, describe, expect, it } from "vitest";

import {
  GitLabLoginSessionStore,
  isGitLabSessionExpiredError,
  parseGitLabDevicePrompt,
  parseGitLabExpiryIso,
} from "./GitLabLoginSessionService.ts";

const tempDirs: string[] = [];
const activeStores: GitLabLoginSessionStore[] = [];

function makeTempDir(prefix: string): string {
  const dir = mkdtempSync(path.join(os.tmpdir(), prefix));
  tempDirs.push(dir);
  return dir;
}

function createFakeGitLabLoginBinary(options?: {
  readonly counterFile?: string;
  readonly logoutLogFile?: string;
  readonly delayFile?: string;
}): string {
  const dir = makeTempDir("saint-gitlab-login-test-");
  const binPath = path.join(dir, "gitlab-login");
  const counterFile = options?.counterFile ?? path.join(dir, "counter");
  const logoutLogFile = options?.logoutLogFile ?? path.join(dir, "logout.log");
  const delayFile = options?.delayFile ?? "";
  writeFileSync(
    binPath,
    `#!/bin/sh
case "$1" in
  login)
    n=0
    if [ -f "${counterFile}" ]; then
      n=$(cat "${counterFile}")
    fi
    n=$((n + 1))
    printf '%s' "$n" > "${counterFile}"
    echo "Mở https://gitlab.devops.systematicfunctions.com/oauth/authorize và nhập mã: ABCD-123$n" >&2
    if [ -n "${delayFile}" ] && [ -f "${delayFile}" ]; then
      sleep 5
    fi
    if [ -n "\${GITLAB_LOGIN_TOKEN:-}" ]; then
      printf 'relogin-revoked:%s\\n' "$GITLAB_LOGIN_TOKEN" >> "${logoutLogFile}"
    fi
    exp=$(( $(date +%s) + 7200 ))
    echo "export GITLAB_LOGIN_TOKEN='secret-tok-v$n'"
    echo "export GITLAB_LOGIN_EXPIRES='$exp'"
    echo "export GITLAB_EPHEMERAL_TOKEN='secret-tok-v$n'"
    echo "export GIT_AUTHOR_NAME='Nam Bui'"
    ;;
  status)
    echo "✓ Đã đăng nhập GitLab (Nam Bui) tới 23:59"
    ;;
  api)
    printf 'API_TOKEN=%s|PATH=%s\\n' "\${GITLAB_LOGIN_TOKEN:-<empty>}" "$2"
    ;;
  logout)
    printf '%s\\n' "\${GITLAB_EPHEMERAL_TOKEN:-none}" >> "${logoutLogFile}"
    echo "unset GITLAB_LOGIN_TOKEN GITLAB_LOGIN_EXPIRES"
    echo "unset GITLAB_EPHEMERAL_TOKEN"
    echo "unset GIT_AUTHOR_NAME"
    ;;
  *)
    exit 1
    ;;
esac
`,
    "utf8",
  );
  chmodSync(binPath, 0o755);
  return binPath;
}

function createFakeRealGitDir(): string {
  const dir = makeTempDir("saint-real-git-");
  const gitPath = path.join(dir, "git");
  writeFileSync(
    gitPath,
    `#!/bin/sh
printf 'TOKEN=%s|AUTHOR=%s|ARGS=%s\\n' "\${GITLAB_EPHEMERAL_TOKEN:-<empty>}" "\${GIT_AUTHOR_NAME:-<empty>}" "$*"
`,
    "utf8",
  );
  chmodSync(gitPath, 0o755);
  return dir;
}

afterEach(async () => {
  while (activeStores.length > 0) {
    const store = activeStores.pop();
    if (store) await store.disposeAll();
  }
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop();
    if (dir) rmSync(dir, { recursive: true, force: true });
  }
});

describe("GitLabLoginSessionService", () => {
  it("parses device-flow URL and user code from Vietnamese and English prompts", () => {
    const parsed = parseGitLabDevicePrompt(
      "Mở link https://gitlab.devops.systematicfunctions.com/oauth/device và nhập mã: WXYZ-9876.",
    );
    expect(parsed).toEqual({
      verificationUrl: "https://gitlab.devops.systematicfunctions.com/oauth/device",
      userCode: "WXYZ-9876",
    });
  });

  it("parses HH:MM expiry timestamps and detects expired session errors", () => {
    const now = new Date("2026-12-15T14:00:00.000Z").getTime();
    const iso = parseGitLabExpiryIso("✓ Đã đăng nhập GitLab tới 16:30", now);
    expect(Number.isFinite(Date.parse(iso))).toBe(true);
    expect(isGitLabSessionExpiredError("fatal: phiên GitLab hết hạn")).toBe(true);
    expect(isGitLabSessionExpiredError("normal git error")).toBe(false);
  });

  it("captures env delta in memory per ClientScope via FD 3 without leaking across scopes", async () => {
    const logDir = makeTempDir("saint-gitlab-logs-");
    const logoutLogFile = path.join(logDir, "logout.log");
    const binPath = createFakeGitLabLoginBinary({ logoutLogFile });
    const store = new GitLabLoginSessionStore({ command: binPath });
    activeStores.push(store);

    expect(await store.isAvailable()).toBe(true);

    const authenticated = new Promise<void>((resolve) => {
      store.subscribe("alice-00000001", (event) => {
        if (event.status.authenticated) resolve();
      });
    });

    await store.startLogin("alice-00000001");
    await authenticated;

    expect(store.getEnv("alice-00000001")).toMatchObject({
      GITLAB_LOGIN_TOKEN: "secret-tok-v1",
      GITLAB_EPHEMERAL_TOKEN: "secret-tok-v1",
      GIT_AUTHOR_NAME: "Nam Bui",
    });
    expect(store.getEnv("bob-00000002")).toEqual({});
    expect(store.getSoleActiveEnv()).toMatchObject({
      GITLAB_LOGIN_TOKEN: "secret-tok-v1",
      GITLAB_EPHEMERAL_TOKEN: "secret-tok-v1",
      GIT_AUTHOR_NAME: "Nam Bui",
    });
    expect(process.env.GITLAB_EPHEMERAL_TOKEN).toBeUndefined();

    const afterLogout = await store.logout("alice-00000001");
    expect(afterLogout.authenticated).toBe(false);
    expect(afterLogout.expired).toBe(false);
    expect(store.getEnv("alice-00000001")).toEqual({});
    expect(readFileSync(logoutLogFile, "utf8").trim()).toBe("secret-tok-v1");
  });

  it("updates running remote sessions live across expiry and re-login without restarting them", async () => {
    const dir = makeTempDir("saint-gitlab-e2e-");
    const delayFile = path.join(dir, "delay");
    const logoutLogFile = path.join(dir, "logout.log");
    const binPath = createFakeGitLabLoginBinary({ delayFile, logoutLogFile });
    const realGitDir = createFakeRealGitDir();
    const store = new GitLabLoginSessionStore({
      command: binPath,
      shimBaseDir: path.join(dir, "shim"),
    });
    activeStores.push(store);

    // 1) Remote terminal / agent starts BEFORE login with the dynamic git shim env.
    await store.getStatus("alice-00000001");
    const runningSessionEnv = {
      ...process.env,
      ...store.getShimEnv(
        "alice-00000001",
        `${realGitDir}${path.delimiter}${path.dirname(binPath)}`,
      ),
    };
    const runInRunningSession = (cmd: string, args: string[]) =>
      new Promise<{ stdout: string; stderr: string; status: number | null }>((resolve, reject) => {
        const child = spawn(cmd, args, { env: runningSessionEnv });
        let stdout = "";
        let stderr = "";
        child.stdout.setEncoding("utf8");
        child.stderr.setEncoding("utf8");
        child.stdout.on("data", (chunk: string) => {
          stdout += chunk;
        });
        child.stderr.on("data", (chunk: string) => {
          stderr += chunk;
        });
        child.once("error", reject);
        child.once("close", (status) => resolve({ stdout, stderr, status }));
      });
    const runGitInRunningSession = (args: string[]) => runInRunningSession("git", args);

    // Before login: empty token
    expect((await runGitInRunningSession(["pull"])).stdout.trim()).toBe(
      "TOKEN=<empty>|AUTHOR=<empty>|ARGS=pull",
    );

    // 2) First login succeeds -> SAME running session picks up v1 token live.
    const waitForAuth = () =>
      new Promise<void>((resolve) => {
        const unsub = store.subscribe("alice-00000001", (event) => {
          if (event.status.authenticated && !event.status.pendingFlow) {
            unsub();
            resolve();
          }
        });
      });

    const firstLoginDone = waitForAuth();
    await store.startLogin("alice-00000001");
    await firstLoginDone;

    expect((await runGitInRunningSession(["push", "origin", "main"])).stdout.trim()).toBe(
      "TOKEN=secret-tok-v1|AUTHOR=Nam Bui|ARGS=push origin main",
    );

    // 3) Re-login started then cancelled while v1 is active -> v1 remains untouched!
    writeFileSync(delayFile, "1", "utf8");
    const pendingStatus = await store.startLogin("alice-00000001");
    expect(pendingStatus.pendingFlow).not.toBeNull();
    expect(pendingStatus.authenticated).toBe(true);
    await store.cancelLogin("alice-00000001");
    expect((await runGitInRunningSession(["fetch"])).stdout.trim()).toBe(
      "TOKEN=secret-tok-v1|AUTHOR=Nam Bui|ARGS=fetch",
    );

    // 4) Token expires after 2h -> markExpired clears token & marks expired without killing session.
    store.markExpired("alice-00000001", "fatal: phiên GitLab hết hạn");
    const expiredStatus = await store.getStatus("alice-00000001");
    expect(expiredStatus.authenticated).toBe(false);
    expect(expiredStatus.expired).toBe(true);
    expect((await runGitInRunningSession(["pull"])).stdout.trim()).toBe(
      "TOKEN=<empty>|AUTHOR=<empty>|ARGS=pull",
    );

    // 5) User re-logs in -> SAME running session immediately receives v3 token (v2 was cancelled).
    rmSync(delayFile, { force: true });
    const reloginDone = waitForAuth();
    await store.startLogin("alice-00000001");
    await reloginDone;

    const afterReloginStatus = await store.getStatus("alice-00000001");
    expect(afterReloginStatus.authenticated).toBe(true);
    expect(afterReloginStatus.expired).toBe(false);
    const reloginToken = store.getEnv("alice-00000001").GITLAB_EPHEMERAL_TOKEN;
    expect(reloginToken).toBeDefined();
    expect(reloginToken).not.toBe("secret-tok-v1");
    expect((await runGitInRunningSession(["pull"])).stdout.trim()).toBe(
      `TOKEN=${reloginToken}|AUTHOR=Nam Bui|ARGS=pull`,
    );
    expect((await runInRunningSession("gitlab-login", ["api", "user"])).stdout.trim()).toBe(
      `API_TOKEN=${reloginToken}|PATH=user`,
    );

    // 5b) /shell-env serves versioned shell exports for interactive terminals and 204 when unchanged.
    const shimUrl = runningSessionEnv.SAINT_GITLAB_SHIM_URL!;
    const shimToken = runningSessionEnv.SAINT_GITLAB_SHIM_TOKEN!;
    const shellEnvUrl = shimUrl.replace(/\/env$/, "/shell-env");
    expect(runningSessionEnv.SAINT_GITLAB_SHIM_BIN_DIR).toBeDefined();
    const firstShellRes = await fetch(`${shellEnvUrl}?since=0`, {
      headers: {
        Authorization: `Bearer ${shimToken}`,
        "X-Saint-Client-Scope": "alice-00000001",
      },
    });
    expect(firstShellRes.status).toBe(200);
    const firstShellBody = await firstShellRes.text();
    expect(firstShellBody).toContain(`export GITLAB_EPHEMERAL_TOKEN='${reloginToken}'`);
    const verMatch = firstShellBody.match(/_SAINT_GITLAB_ENV_VER=(\d+)/);
    expect(verMatch?.[1]).toBeDefined();
    const cachedRes = await fetch(`${shellEnvUrl}?since=${verMatch![1]}`, {
      headers: {
        Authorization: `Bearer ${shimToken}`,
        "X-Saint-Client-Scope": "alice-00000001",
      },
    });
    expect(cachedRes.status).toBe(204);

    // 6) Logout revokes the latest token and immediately strips token from the running session.
    await store.logout("alice-00000001");
    expect((await runGitInRunningSession(["pull"])).stdout.trim()).toBe(
      "TOKEN=<empty>|AUTHOR=<empty>|ARGS=pull",
    );
    const afterLogoutShellRes = await fetch(`${shellEnvUrl}?since=${verMatch![1]}`, {
      headers: {
        Authorization: `Bearer ${shimToken}`,
        "X-Saint-Client-Scope": "alice-00000001",
      },
    });
    expect(afterLogoutShellRes.status).toBe(200);
    expect(await afterLogoutShellRes.text()).toContain("unset GITLAB_EPHEMERAL_TOKEN");
    expect(readFileSync(logoutLogFile, "utf8").trim()).toBe(reloginToken);
  });
});
