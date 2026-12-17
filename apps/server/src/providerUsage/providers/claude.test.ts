// FILE: providerUsage/providers/claude.test.ts
// Purpose: Covers Claude's CLI-delegated token lifecycle — expired/rejected credentials trigger
// a `claude auth status` nudge (never a direct OAuth token call, which would burn the CLI's
// single-use rotating refresh token) — plus source fallthrough and rate-limit resilience.

import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import nodePath from "node:path";

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { outboundHttp } from "@saint/shared/outboundHttp";
import {
  __resetClaudeUsageRateLimitState,
  __setClaudeSessionUsageReaderForTests,
  claudeUsageFetcher,
} from "./claude";

const { readKeychainPasswordMock } = vi.hoisted(() => ({
  readKeychainPasswordMock: vi.fn(),
}));

vi.mock("../credentials", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../credentials")>()),
  readKeychainPassword: readKeychainPasswordMock,
}));

const NOW_MS = 1_780_000_000_000;

const tempDirs: string[] = [];

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

function rateLimitedResponse(retryAfterSeconds?: number): Response {
  const headers: Record<string, string> = { "Content-Type": "application/json" };
  if (retryAfterSeconds !== undefined) {
    headers["Retry-After"] = String(retryAfterSeconds);
  }
  return new Response(JSON.stringify({ error: "rate_limited" }), { status: 429, headers });
}

function stubOutboundFetch(
  fetchMock: (url: string | URL | Request, init?: RequestInit) => Promise<Response>,
): void {
  vi.spyOn(outboundHttp, "request").mockImplementation(async (input) => {
    const response = await fetchMock(input.url, {
      ...(input.method === undefined ? {} : { method: input.method }),
      headers: input.headers,
      ...(input.body === undefined ? {} : { body: input.body }),
    });
    return {
      status: response.status,
      headers: response.headers,
      body: new Uint8Array(await response.arrayBuffer()),
      url: String(input.url),
    };
  });
}

function makeClaudeHome(creds: Record<string, unknown>) {
  const homeDir = mkdtempSync(nodePath.join(os.tmpdir(), "saint-claude-usage-"));
  tempDirs.push(homeDir);
  const claudeDir = nodePath.join(homeDir, ".claude");
  mkdirSync(claudeDir, { recursive: true });
  const credentialsPath = nodePath.join(claudeDir, ".credentials.json");
  writeFileSync(credentialsPath, JSON.stringify({ claudeAiOauth: creds }), "utf8");
  return { homeDir, credentialsPath };
}

function makeClaudeConfigDir(creds: Record<string, unknown>) {
  const configDir = mkdtempSync(nodePath.join(os.tmpdir(), "saint-claude-config-"));
  tempDirs.push(configDir);
  const credentialsPath = nodePath.join(configDir, ".credentials.json");
  writeFileSync(credentialsPath, JSON.stringify({ claudeAiOauth: creds }), "utf8");
  return { configDir, credentialsPath };
}

function writeClaudeCreds(credentialsPath: string, creds: Record<string, unknown>): void {
  writeFileSync(credentialsPath, JSON.stringify({ claudeAiOauth: creds }), "utf8");
}

/** Install a session usage reader so no test starts a real `claude` process; by default the session has no usage to report. */
function stubSessionUsage(
  reader: Parameters<typeof __setClaudeSessionUsageReaderForTests>[0] = async () => null,
) {
  const readerMock = vi.fn(reader!);
  __setClaudeSessionUsageReaderForTests(readerMock);
  return readerMock;
}

beforeEach(() => {
  __resetClaudeUsageRateLimitState();
  readKeychainPasswordMock.mockReset();
  readKeychainPasswordMock.mockResolvedValue(null);
  stubSessionUsage();
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  __resetClaudeUsageRateLimitState();
  __setClaudeSessionUsageReaderForTests(null);
  for (const dir of tempDirs.splice(0)) {
    rmSync(dir, { recursive: true, force: true });
  }
});

describe("claudeUsageFetcher", () => {
  it("does not show stored-account usage for an account using an environment token", async () => {
    const { homeDir } = makeClaudeHome({
      accessToken: "different-account-token",
      expiresAt: NOW_MS + 60 * 60 * 1000,
    });
    const fetchMock = vi.fn(async () => jsonResponse({ five_hour: { utilization: 80 } }));
    stubOutboundFetch(fetchMock);
    const context = {
      homeDir,
      env: { CLAUDE_CODE_OAUTH_TOKEN: "setup-token" },
      platform: "linux" as const,
      nowMs: NOW_MS,
    };
    const snapshot = await claudeUsageFetcher.fetch(context);
    expect(snapshot.status).toBe("unsupported");
    expect(snapshot.detail).toContain("environment-token");
    expect(fetchMock).not.toHaveBeenCalled();
    expect(readKeychainPasswordMock).not.toHaveBeenCalled();
    expect(await claudeUsageFetcher.cacheKey!(context)).not.toBe(
      await claudeUsageFetcher.cacheKey!({ ...context, env: {} }),
    );
  });

  it("explains why inference-only credentials cannot report usage", async () => {
    const { homeDir } = makeClaudeHome({
      accessToken: "inference-token",
      scopes: ["user:inference"],
      expiresAt: NOW_MS + 60 * 60 * 1000,
    });
    const fetchMock = vi.fn();
    stubOutboundFetch(fetchMock);
    const snapshot = await claudeUsageFetcher.fetch({
      homeDir,
      env: {},
      platform: "linux",
      nowMs: NOW_MS,
    });
    expect(snapshot.status).toBe("unsupported");
    expect(snapshot.detail).toContain("user:profile");
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("honors an inherited secure-storage directory before default file credentials", async () => {
    const { homeDir } = makeClaudeHome({
      accessToken: "personal-token",
      expiresAt: NOW_MS + 60 * 60 * 1000,
    });
    const { configDir: secureStorageDir } = makeClaudeConfigDir({
      accessToken: "secure-token",
      expiresAt: NOW_MS + 60 * 60 * 1000,
    });
    stubOutboundFetch(async (_url, init) =>
      jsonResponse({
        five_hour: {
          utilization:
            new Headers(init?.headers).get("Authorization") === "Bearer secure-token" ? 31 : 9,
        },
      }),
    );
    const snapshot = await claudeUsageFetcher.fetch({
      homeDir,
      env: { CLAUDE_SECURESTORAGE_CONFIG_DIR: secureStorageDir },
      platform: "linux",
      nowMs: NOW_MS,
    });
    expect(snapshot.limits).toMatchObject([{ usedPercent: 31 }]);
  });

  it("reads the selected macOS account's hashed Keychain service", async () => {
    const homeDir = mkdtempSync(nodePath.join(os.tmpdir(), "saint-claude-keychain-"));
    tempDirs.push(homeDir);
    readKeychainPasswordMock.mockImplementation(async (input) =>
      input.service === "Claude Code-credentials-c3c34646"
        ? JSON.stringify({
            claudeAiOauth: {
              accessToken: "work-token",
              expiresAt: NOW_MS + 60 * 60 * 1000,
            },
          })
        : null,
    );
    const fetchMock = vi.fn(async (_url, init) => {
      expect(new Headers(init?.headers).get("Authorization")).toBe("Bearer work-token");
      return jsonResponse({ five_hour: { utilization: 31 } });
    });
    stubOutboundFetch(fetchMock);

    const snapshot = await claudeUsageFetcher.fetch({
      homeDir,
      env: { CLAUDE_CONFIG_DIR: "/accounts/claude-work", USER: "current-user" },
      platform: "darwin",
      nowMs: NOW_MS,
      isolateCredentials: true,
    });
    expect(snapshot.status).toBe("ok");
    expect(snapshot.limits).toMatchObject([{ usedPercent: 31 }]);
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("does not replace a rejected selected credential with the default account", async () => {
    const { homeDir } = makeClaudeHome({
      accessToken: "personal-token",
      expiresAt: NOW_MS + 60 * 60 * 1000,
    });
    const { configDir } = makeClaudeConfigDir({
      accessToken: "work-token",
      expiresAt: NOW_MS + 60 * 60 * 1000,
    });
    stubSessionUsage();
    stubOutboundFetch(async (_url, init) =>
      new Headers(init?.headers).get("Authorization") === "Bearer work-token"
        ? jsonResponse({}, 401)
        : jsonResponse({ five_hour: { utilization: 9 } }),
    );

    const snapshot = await claudeUsageFetcher.fetch({
      homeDir,
      env: { CLAUDE_CONFIG_DIR: configDir },
      platform: "linux",
      nowMs: NOW_MS,
      isolateCredentials: true,
    });
    expect(snapshot.status).toBe("needs-auth");
  });

  it("prefers the current macOS account before the service-only keychain fallback", async () => {
    const homeDir = mkdtempSync(nodePath.join(os.tmpdir(), "saint-claude-keychain-"));
    tempDirs.push(homeDir);
    readKeychainPasswordMock.mockResolvedValueOnce(null).mockResolvedValueOnce(
      JSON.stringify({
        claudeAiOauth: {
          accessToken: "keychain-access-token",
          expiresAt: NOW_MS + 60 * 60 * 1000,
          scopes: ["user:profile"],
        },
      }),
    );
    stubOutboundFetch(async (_url, init) => {
      expect((init?.headers as Record<string, string>).Authorization).toBe(
        "Bearer keychain-access-token",
      );
      return jsonResponse({ five_hour: { utilization: 7 } });
    });

    const snapshot = await claudeUsageFetcher.fetch({
      homeDir,
      env: { USER: "current-user" },
      platform: "darwin",
      nowMs: NOW_MS,
    });

    expect(snapshot.status).toBe("ok");
    expect(readKeychainPasswordMock).toHaveBeenNthCalledWith(1, {
      service: "Claude Code-credentials",
      account: "current-user",
      platform: "darwin",
    });
    expect(readKeychainPasswordMock).toHaveBeenNthCalledWith(2, {
      service: "Claude Code-credentials",
      platform: "darwin",
    });
  });

  it("asks a Claude session for usage when the stored credential is expired", async () => {
    const { homeDir } = makeClaudeHome({
      accessToken: "expired-access-token",
      refreshToken: "old-refresh-token",
      expiresAt: NOW_MS - 60_000,
      scopes: ["user:profile"],
      subscriptionType: "pro",
    });
    const reader = vi.fn(async () => ({
      rateLimits: { five_hour: { utilization: 12, resets_at: "2026-06-09T12:00:00Z" } },
      subscriptionType: "team",
    }));
    __setClaudeSessionUsageReaderForTests(reader);
    const fetchMock = vi.fn(async () => jsonResponse({}));
    stubOutboundFetch(fetchMock);

    const snapshot = await claudeUsageFetcher.fetch({
      homeDir,
      env: {},
      platform: "linux",
      nowMs: NOW_MS,
      claudeBinaryPath: "/custom/bin/claude",
    });

    expect(snapshot.status).toBe("ok");
    expect(snapshot.limits.find((limit) => limit.window === "5h")?.usedPercent).toBe(12);
    expect(snapshot.planName).toBe("Team");
    // The expired token is never sent anywhere.
    expect(fetchMock).not.toHaveBeenCalled();
    expect(reader).toHaveBeenCalledTimes(1);
    expect(reader).toHaveBeenCalledWith(
      expect.objectContaining({ claudeBinaryPath: "/custom/bin/claude", homeDir }),
    );
  });

  it("asks a Claude session for usage when the usage endpoint rejects the stored token", async () => {
    const { homeDir } = makeClaudeHome({
      accessToken: "stale-access-token",
      refreshToken: "refresh-after-401",
      expiresAt: NOW_MS + 60 * 60 * 1000,
      scopes: ["user:profile"],
    });
    const reader = vi.fn(async () => ({
      rateLimits: { seven_day: { utilization: 45, resets_at: "2026-06-15T12:00:00Z" } },
    }));
    __setClaudeSessionUsageReaderForTests(reader);
    const fetchMock = vi.fn(async () => jsonResponse({ error: "invalid_token" }, 401));
    stubOutboundFetch(fetchMock);

    const snapshot = await claudeUsageFetcher.fetch({
      homeDir,
      env: {},
      platform: "linux",
      nowMs: NOW_MS,
    });

    expect(snapshot.status).toBe("ok");
    expect(snapshot.limits.find((limit) => limit.window === "Weekly")?.usedPercent).toBe(45);
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(reader).toHaveBeenCalledTimes(1);
  });

  it("does not start a Claude session while the stored token works", async () => {
    const { homeDir } = makeClaudeHome({
      accessToken: "good-access-token",
      expiresAt: NOW_MS + 60 * 60 * 1000,
      scopes: ["user:profile"],
    });
    const reader = vi.fn(async () => null);
    __setClaudeSessionUsageReaderForTests(reader);
    stubOutboundFetch(async () => jsonResponse({ five_hour: { utilization: 3 } }));

    const snapshot = await claudeUsageFetcher.fetch({
      homeDir,
      env: {},
      platform: "linux",
      nowMs: NOW_MS,
    });

    expect(snapshot.status).toBe("ok");
    expect(reader).not.toHaveBeenCalled();
  });

  it("reports needs-auth when the session fails to report usage", async () => {
    const { homeDir } = makeClaudeHome({
      accessToken: "expired-access-token",
      expiresAt: NOW_MS - 60_000,
      scopes: ["user:profile"],
    });
    __setClaudeSessionUsageReaderForTests(async () => {
      throw new Error("Claude Code process exited with code 1");
    });
    stubOutboundFetch(async () => jsonResponse({}));

    const snapshot = await claudeUsageFetcher.fetch({
      homeDir,
      env: {},
      platform: "linux",
      nowMs: NOW_MS,
    });

    expect(snapshot.status).toBe("needs-auth");
  });

  it("reports needs-auth for an expired credential when the session has no usage", async () => {
    const { homeDir } = makeClaudeHome({
      accessToken: "expired-access-token",
      refreshToken: "old-refresh-token",
      expiresAt: NOW_MS - 60_000,
      scopes: ["user:profile"],
      subscriptionType: "pro",
    });
    const fetchMock = vi.fn(async () => jsonResponse({}));
    stubOutboundFetch(fetchMock);

    const snapshot = await claudeUsageFetcher.fetch({
      homeDir,
      env: {},
      platform: "linux",
      nowMs: NOW_MS,
    });

    expect(snapshot.status).toBe("needs-auth");
    // Neither the usage endpoint nor the OAuth token endpoint is called.
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("does not retry or refresh when the usage endpoint rejects a stored token", async () => {
    const { homeDir } = makeClaudeHome({
      accessToken: "stale-access-token",
      refreshToken: "refresh-after-401",
      expiresAt: NOW_MS + 60 * 60 * 1000,
      scopes: ["user:profile"],
    });
    const fetchMock = vi.fn(async (url: string | URL | Request) => {
      if (String(url).includes("/oauth/token")) {
        throw new Error("must never call the OAuth token endpoint for Claude");
      }
      return jsonResponse({ error: "invalid_token" }, 401);
    });
    stubOutboundFetch(fetchMock);

    const snapshot = await claudeUsageFetcher.fetch({
      homeDir,
      env: {},
      platform: "linux",
      nowMs: NOW_MS,
    });

    expect(snapshot.status).toBe("needs-auth");
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("falls through to the next credential source when the first token is rejected", async () => {
    const { configDir } = makeClaudeConfigDir({
      accessToken: "shadowing-stale-access-token",
      expiresAt: NOW_MS + 60 * 60 * 1000,
      scopes: ["user:profile"],
      subscriptionType: "pro",
    });
    const { homeDir } = makeClaudeHome({
      accessToken: "valid-home-access-token",
      expiresAt: NOW_MS + 60 * 60 * 1000,
      scopes: ["user:profile"],
      subscriptionType: "max",
      rateLimitTier: "claude_max_subscription_5x",
    });

    const fetchMock = vi.fn(async (_url: string | URL | Request, init?: RequestInit) => {
      const headers = init?.headers as Record<string, string>;
      if (headers.Authorization === "Bearer shadowing-stale-access-token") {
        return jsonResponse({ error: "invalid_token" }, 401);
      }
      expect(headers.Authorization).toBe("Bearer valid-home-access-token");
      return jsonResponse({
        five_hour: { utilization: 56, resets_at: "2026-06-09T12:00:00Z" },
      });
    });
    stubOutboundFetch(fetchMock);

    const snapshot = await claudeUsageFetcher.fetch({
      homeDir,
      env: { CLAUDE_CONFIG_DIR: configDir },
      platform: "linux",
      nowMs: NOW_MS,
    });

    expect(snapshot.status).toBe("ok");
    expect(snapshot.planName).toBe("Max (5x)");
    expect(snapshot.limits.find((limit) => limit.window === "5h")?.usedPercent).toBe(56);
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it("keeps serving the last good usage when Anthropic rate-limits the usage endpoint", async () => {
    const { homeDir } = makeClaudeHome({
      accessToken: "rate-limit-access-token",
      expiresAt: NOW_MS + 60 * 60 * 1000,
      scopes: ["user:profile"],
      subscriptionType: "pro",
    });

    let throttle = false;
    const fetchMock = vi.fn(async () =>
      throttle
        ? rateLimitedResponse(120)
        : jsonResponse({ five_hour: { utilization: 33, resets_at: "2026-06-09T12:00:00Z" } }),
    );
    stubOutboundFetch(fetchMock);

    const ctx = { homeDir, env: {}, platform: "linux" as const, nowMs: NOW_MS };

    const first = await claudeUsageFetcher.fetch(ctx);
    expect(first.status).toBe("ok");
    expect(first.limits.find((limit) => limit.window === "5h")?.usedPercent).toBe(33);

    // Next poll is throttled: keep the last values, mark them stale, and honor Retry-After (~2m).
    throttle = true;
    const throttled = await claudeUsageFetcher.fetch(ctx);
    expect(throttled.status).toBe("ok");
    expect(throttled.limits.find((limit) => limit.window === "5h")?.usedPercent).toBe(33);
    expect(throttled.detail).toContain("rate-limiting");
    expect(throttled.detail).toContain("~2m");
    expect(fetchMock).toHaveBeenCalledTimes(2);

    // While the cooldown is active, subsequent polls serve the cache without re-hitting Anthropic.
    const cached = await claudeUsageFetcher.fetch({ ...ctx, nowMs: NOW_MS + 30_000 });
    expect(cached.status).toBe("ok");
    expect(cached.limits.find((limit) => limit.window === "5h")?.usedPercent).toBe(33);
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it("does not serve cached cooldown usage after Claude credentials switch", async () => {
    const { homeDir, credentialsPath } = makeClaudeHome({
      accessToken: "first-rate-limit-access-token",
      expiresAt: NOW_MS + 60 * 60 * 1000,
      scopes: ["user:profile"],
      subscriptionType: "pro",
    });

    let throttle = false;
    const authorizations: string[] = [];
    const fetchMock = vi.fn(async (_url: string | URL | Request, init?: RequestInit) => {
      const authorization = (init?.headers as Record<string, string> | undefined)?.Authorization;
      if (authorization === undefined) {
        throw new Error("Claude usage request did not include an Authorization header");
      }
      authorizations.push(authorization);
      return throttle
        ? rateLimitedResponse(120)
        : jsonResponse({ five_hour: { utilization: 33, resets_at: "2026-06-09T12:00:00Z" } });
    });
    stubOutboundFetch(fetchMock);

    const ctx = { homeDir, env: {}, platform: "linux" as const, nowMs: NOW_MS };

    const first = await claudeUsageFetcher.fetch(ctx);
    expect(first.status).toBe("ok");
    expect(first.limits.find((limit) => limit.window === "5h")?.usedPercent).toBe(33);

    throttle = true;
    const throttled = await claudeUsageFetcher.fetch(ctx);
    expect(throttled.status).toBe("ok");
    expect(throttled.limits.find((limit) => limit.window === "5h")?.usedPercent).toBe(33);

    writeClaudeCreds(credentialsPath, {
      accessToken: "second-rate-limit-access-token",
      expiresAt: NOW_MS + 60 * 60 * 1000,
      scopes: ["user:profile"],
      subscriptionType: "pro",
    });

    const afterSwitch = await claudeUsageFetcher.fetch({ ...ctx, nowMs: NOW_MS + 30_000 });
    expect(afterSwitch.status).toBe("error");
    expect(afterSwitch.limits).toHaveLength(0);
    expect(afterSwitch.detail).toContain("rate-limiting");
    expect(fetchMock).toHaveBeenCalledTimes(3);
    expect(authorizations).toEqual([
      "Bearer first-rate-limit-access-token",
      "Bearer first-rate-limit-access-token",
      "Bearer second-rate-limit-access-token",
    ]);
  });

  it("surfaces a rate-limit error when throttled before any successful fetch", async () => {
    const { homeDir } = makeClaudeHome({
      accessToken: "cold-rate-limit-token",
      expiresAt: NOW_MS + 60 * 60 * 1000,
      scopes: ["user:profile"],
    });

    const fetchMock = vi.fn(async () => rateLimitedResponse());
    stubOutboundFetch(fetchMock);

    const ctx = { homeDir, env: {}, platform: "linux" as const, nowMs: NOW_MS };
    const snapshot = await claudeUsageFetcher.fetch(ctx);

    expect(snapshot.status).toBe("error");
    expect(snapshot.detail).toContain("rate-limiting");
    expect(snapshot.limits).toHaveLength(0);
    expect(fetchMock).toHaveBeenCalledTimes(1);

    // Even with no cached usage to show, the cooldown must stop us from hammering the throttled
    // endpoint on every poll.
    const duringCooldown = await claudeUsageFetcher.fetch({ ...ctx, nowMs: NOW_MS + 30_000 });
    expect(duringCooldown.status).toBe("error");
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });
});
