// FILE: providerUsage/providers/claude.ts
// Purpose: Live Claude (Anthropic) usage fetcher. Reads the Claude Code OAuth token from
// ~/.claude/.credentials.json or the macOS keychain ("Claude Code-credentials", possibly
// hex-encoded) read-only, and calls the OAuth usage endpoint, mapping the 5h/weekly windows,
// the per-model weekly windows (Fable, Sonnet, Opus) + extra-usage credits.
//
// Never renew a Claude login here, by token call or by starting a CLI command: an interrupted
// renewal invalidates the saved login. When the stored token cannot be used, usage is asked of a
// short Claude session, which owns its token.

import { createHash } from "node:crypto";
import nodePath from "node:path";

import type {
  ServerProviderUsageLimit,
  ServerProviderUsageLine,
  ServerProviderUsageSnapshot,
} from "@saint/contracts";

import { createLogger } from "../../logger";
import { buildClaudeProcessEnv } from "../../provider/claudeProcessEnv";
import { withClaudeProbeSession } from "../../provider/claudeProbeSession.ts";
import {
  credentialFingerprint,
  decodeKeychainJson,
  readJsonFile,
  readKeychainPassword,
} from "../credentials";
import { fetchJson, isAuthFailureStatus, isRateLimitStatus, parseRetryAfterMs } from "../http";
import {
  asFiniteNumber,
  asRecord,
  asString,
  buildSnapshot,
  clampPercent,
  errorSnapshot,
  formatUsd,
  isoFromString,
  needsAuthSnapshot,
  titleCase,
  unsupportedSnapshot,
} from "../parse";
import { createRateLimitResilience } from "../rateLimitResilience";
import type { ProviderUsageContext, ProviderUsageFetcher } from "../types";

const log = createLogger("provider-usage:claude");

const SOURCE = "claude-oauth-usage";
const USAGE_URL = "https://api.anthropic.com/api/oauth/usage";
const KEYCHAIN_SERVICE = "Claude Code-credentials";
const SESSION_WINDOW_MINS = 5 * 60;
const WEEKLY_WINDOW_MINS = 7 * 24 * 60;
// Legacy top-level per-model weekly keys, used only when `limits[]` lacks a scoped row for them.
const LEGACY_MODEL_WEEKLY_WINDOWS: ReadonlyArray<readonly [label: string, key: string]> = [
  ["Fable", "seven_day_fable"],
  ["Sonnet", "seven_day_sonnet"],
  ["Opus", "seven_day_opus"],
];

type ClaudeCredSource = { kind: "file"; path: string } | { kind: "keychain" };

interface ClaudeCreds {
  accessToken: string;
  refreshToken: string | undefined;
  expiresAtMs: number | undefined;
  subscriptionType: string | undefined;
  rateLimitTier: string | undefined;
  scopes: ReadonlyArray<string>;
  source: ClaudeCredSource;
}

function readScopes(oauth: Record<string, unknown> | null): ReadonlyArray<string> {
  if (Array.isArray(oauth?.scopes)) {
    return oauth.scopes.filter((scope): scope is string => typeof scope === "string");
  }
  const scopeText = asString(oauth?.scope);
  return scopeText ? scopeText.split(/\s+/u).filter((scope) => scope.length > 0) : [];
}

function readClaudeCreds(
  record: Record<string, unknown> | null,
  source: ClaudeCredSource,
): ClaudeCreds | null {
  const oauth = asRecord(record?.claudeAiOauth);
  const accessToken = asString(oauth?.accessToken);
  if (!accessToken) {
    return null;
  }
  return {
    accessToken,
    refreshToken: asString(oauth?.refreshToken),
    expiresAtMs: asFiniteNumber(oauth?.expiresAt),
    subscriptionType: asString(oauth?.subscriptionType),
    rateLimitTier: asString(oauth?.rateLimitTier),
    scopes: readScopes(oauth),
    source,
  };
}

async function resolveClaudeCredCandidates(ctx: ProviderUsageContext): Promise<ClaudeCreds[]> {
  const candidates: ClaudeCreds[] = [];
  const paths: string[] = [];
  const secureStorageDir = ctx.env.CLAUDE_SECURESTORAGE_CONFIG_DIR;
  const strictCredentials = ctx.isolateCredentials || secureStorageDir !== undefined;
  if (strictCredentials) {
    const credentialDir =
      secureStorageDir !== undefined
        ? secureStorageDir || nodePath.join(ctx.homeDir, ".claude")
        : (ctx.env.CLAUDE_CONFIG_DIR ?? nodePath.join(ctx.homeDir, ".claude"));
    paths.push(nodePath.join(credentialDir.normalize("NFC"), ".credentials.json"));
  } else if (ctx.env.CLAUDE_CONFIG_DIR) {
    paths.push(nodePath.join(ctx.env.CLAUDE_CONFIG_DIR, ".credentials.json"));
  }
  if (!strictCredentials) {
    paths.push(nodePath.join(ctx.homeDir, ".claude", ".credentials.json"));
  }

  for (const path of paths) {
    const record = asRecord(await readJsonFile(path));
    const creds = readClaudeCreds(record, { kind: "file", path });
    if (creds) {
      candidates.push(creds);
    }
  }

  // Claude keys custom secure/config directories by the first eight SHA-256 hex
  // characters of their NFC spelling. HOME alone does not scope its Keychain item.
  const keychainDirectory =
    secureStorageDir !== undefined ? secureStorageDir : ctx.env.CLAUDE_CONFIG_DIR;
  if (strictCredentials && keychainDirectory === undefined) {
    return candidates;
  }
  const keychainService = keychainDirectory
    ? `${KEYCHAIN_SERVICE}-${createHash("sha256").update(keychainDirectory.normalize("NFC")).digest("hex").slice(0, 8)}`
    : KEYCHAIN_SERVICE;
  const keychainAccount = asString(ctx.env.USER) ?? asString(ctx.env.LOGNAME);
  const accountKeychain =
    keychainAccount === undefined
      ? null
      : await readKeychainPassword({
          service: keychainService,
          account: keychainAccount,
          platform: ctx.platform,
        });
  const keychain =
    accountKeychain ??
    (await readKeychainPassword({
      service: keychainService,
      platform: ctx.platform,
    }));
  if (keychain) {
    const creds = readClaudeCreds(asRecord(decodeKeychainJson(keychain)), { kind: "keychain" });
    if (creds) {
      candidates.push(creds);
    }
  }
  return candidates;
}

function hasProfileScope(creds: ClaudeCreds): boolean {
  return creds.scopes.length === 0 || creds.scopes.includes("user:profile");
}

function isExpiredClaudeCreds(creds: ClaudeCreds, nowMs: number): boolean {
  return creds.expiresAtMs !== undefined && creds.expiresAtMs <= nowMs;
}

function claudePlanName(creds: ClaudeCreds): string | undefined {
  if (!creds.subscriptionType) {
    return undefined;
  }
  let name = titleCase(creds.subscriptionType);
  const tier = creds.rateLimitTier?.match(/(\d+x)/iu)?.[1];
  if (tier) {
    name += ` (${tier.toLowerCase()})`;
  }
  return name;
}

// Builds a non-secret cooldown key tied to the credential currently resolved from disk/keychain.
function claudeCredentialCacheKey(ctx: ProviderUsageContext, creds: ClaudeCreds): string {
  const stableSecret = creds.refreshToken ?? creds.accessToken;
  return `${ctx.homeDir}:${credentialFingerprint(stableSecret)}`;
}

function claudeCredentialsCacheKey(
  ctx: ProviderUsageContext,
  credentials: ReadonlyArray<ClaudeCreds>,
): string {
  if (credentials.length === 0) {
    return `${ctx.homeDir}:none`;
  }
  return credentials.map((creds) => claudeCredentialCacheKey(ctx, creds)).join("|");
}

export function parseClaudeUsage(input: { json: unknown; nowMs: number; planName?: string }) {
  const root = asRecord(input.json);
  const limits: ServerProviderUsageLimit[] = [];
  const usageLines: ServerProviderUsageLine[] = [];

  const pushLimit = (
    label: string,
    percent: number | undefined,
    resetsAtValue: unknown,
    windowDurationMins: number,
  ): void => {
    const usedPercent = clampPercent(percent);
    const resetsAt = isoFromString(resetsAtValue);
    if (usedPercent === undefined && !resetsAt) {
      return;
    }
    limits.push({
      window: label,
      ...(usedPercent !== undefined ? { usedPercent } : {}),
      ...(resetsAt ? { resetsAt } : {}),
      windowDurationMins,
    });
  };

  const pushWindow = (label: string, windowValue: unknown, windowDurationMins: number): void => {
    const window = asRecord(windowValue);
    if (!window) {
      return;
    }
    pushLimit(label, asFiniteNumber(window.utilization), window.resets_at, windowDurationMins);
  };

  pushWindow("5h", root?.five_hour, SESSION_WINDOW_MINS);
  pushWindow("Weekly", root?.seven_day, WEEKLY_WINDOW_MINS);

  // Per-model weekly windows. Anthropic moved these off the legacy top-level `seven_day_<model>`
  // keys (which now come back null) into `limits[]` as `weekly_scoped` rows named by
  // `scope.model.display_name` (e.g. "Fable"). Read the array first, then fall back to the legacy
  // keys for any model the array did not cover so older responses keep working.
  const scopedLabels = new Set<string>();
  for (const entry of Array.isArray(root?.limits) ? root.limits : []) {
    const scoped = asRecord(entry);
    if (scoped?.kind !== "weekly_scoped") {
      continue;
    }
    const label = asString(asRecord(asRecord(scoped.scope)?.model)?.display_name)?.trim();
    if (!label || scopedLabels.has(label)) {
      continue;
    }
    scopedLabels.add(label);
    pushLimit(label, asFiniteNumber(scoped.percent), scoped.resets_at, WEEKLY_WINDOW_MINS);
  }
  for (const [label, key] of LEGACY_MODEL_WEEKLY_WINDOWS) {
    if (!scopedLabels.has(label)) {
      pushWindow(label, root?.[key], WEEKLY_WINDOW_MINS);
    }
  }

  const extra = asRecord(root?.extra_usage);
  if (extra && extra.is_enabled !== false) {
    const usedCredits = asFiniteNumber(extra.used_credits);
    const monthlyLimit = asFiniteNumber(extra.monthly_limit);
    if (usedCredits !== undefined) {
      const usedUsd = formatUsd(usedCredits / 100);
      const value =
        monthlyLimit && monthlyLimit > 0
          ? `${usedUsd} of ${formatUsd(monthlyLimit / 100)}`
          : `${usedUsd} spent`;
      usageLines.push({ label: "Extra usage", value });
    }
  }

  return buildSnapshot({
    provider: "claudeAgent",
    nowMs: input.nowMs,
    status: "ok",
    source: SOURCE,
    limits,
    usageLines,
    ...(input.planName ? { planName: input.planName } : {}),
  });
}

// --- Rate-limit resilience ------------------------------------------------------------------------
// Anthropic throttles the usage endpoint for heavy Claude Code users; a bare 429 (or a transient
// blip) must not blank the usage panel. The shared helper remembers the last clean fetch per account
// and keeps serving it — with a staleness note — while backing off. Keyed by a credential fingerprint
// so a removed or switched Claude login can't be served another account's cached numbers.
const claudeRateLimit = createRateLimitResilience({
  provider: "claudeAgent",
  source: SOURCE,
  detail: (retryMins) =>
    `Anthropic is rate-limiting usage checks — showing your last values, retrying in ~${retryMins}m. Manual refreshes only extend the limit.`,
});

/** Test-only: clear the cross-call last-good/cooldown memory so cases start from a cold state. */
export function __resetClaudeUsageRateLimitState(): void {
  claudeRateLimit.reset();
}

const SESSION_USAGE_TIMEOUT_MS = 20_000;

interface ClaudeSessionUsage {
  readonly rateLimits: unknown;
  readonly subscriptionType?: string | undefined;
}

type ClaudeSessionUsageReader = (ctx: ProviderUsageContext) => Promise<ClaudeSessionUsage | null>;

const readClaudeSessionUsageFromCli: ClaudeSessionUsageReader = async (ctx) => {
  const timeout = new AbortController();
  const timer = setTimeout(() => timeout.abort(), SESSION_USAGE_TIMEOUT_MS);
  try {
    return await withClaudeProbeSession(
      {
        binaryPath: ctx.claudeBinaryPath,
        env: buildClaudeProcessEnv({
          env: ctx.env,
          ...(ctx.homeDir ? { homeDir: ctx.homeDir } : {}),
        }),
        signal: timeout.signal,
      },
      async (query) => {
        await query.initializationResult();
        // Only the rate limits are read; skip the local transcript scan.
        const usage = await query.usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET({
          skipBehaviors: true,
        });
        return usage.rate_limits_available && usage.rate_limits
          ? {
              rateLimits: usage.rate_limits,
              subscriptionType: usage.subscription_type ?? undefined,
            }
          : null;
      },
    );
  } finally {
    clearTimeout(timer);
  }
};

let readClaudeSessionUsage: ClaudeSessionUsageReader = readClaudeSessionUsageFromCli;

export function __setClaudeSessionUsageReaderForTests(
  reader: ClaudeSessionUsageReader | null,
): void {
  readClaudeSessionUsage = reader ?? readClaudeSessionUsageFromCli;
}

async function fetchClaudeSessionUsageSnapshot(
  ctx: ProviderUsageContext,
): Promise<ServerProviderUsageSnapshot | null> {
  const account = ctx.instanceId ?? "claudeAgent";
  const startedAtMs = Date.now();
  try {
    const usage = await readClaudeSessionUsage(ctx);
    log.info("claude session usage", {
      account,
      outcome: usage ? "available" : "unavailable",
      durationMs: Date.now() - startedAtMs,
    });
    if (!usage) return null;
    return parseClaudeUsage({
      json: usage.rateLimits,
      nowMs: ctx.nowMs,
      ...(usage.subscriptionType ? { planName: titleCase(usage.subscriptionType) } : {}),
    });
  } catch (cause) {
    log.warn("claude session usage", {
      account,
      outcome: "failed",
      durationMs: Date.now() - startedAtMs,
      message: cause instanceof Error ? cause.message : String(cause),
    });
    return null;
  }
}

export const claudeUsageFetcher: ProviderUsageFetcher = {
  provider: "claudeAgent",
  async cacheKey(ctx) {
    if (ctx.env.CLAUDE_CODE_OAUTH_TOKEN?.trim()) {
      return `environment:${credentialFingerprint(ctx.env.CLAUDE_CODE_OAUTH_TOKEN)}`;
    }
    return claudeCredentialsCacheKey(ctx, await resolveClaudeCredCandidates(ctx));
  },
  async fetch(ctx) {
    if (ctx.env.CLAUDE_CODE_OAUTH_TOKEN?.trim()) {
      return unsupportedSnapshot(
        "claudeAgent",
        ctx.nowMs,
        SOURCE,
        "Live usage is unavailable for environment-token authentication. Tokens from `claude setup-token` support chats but do not include the user:profile scope needed for usage.",
      );
    }
    const candidates = await resolveClaudeCredCandidates(ctx);
    if (candidates.length === 0) {
      const sessionSnapshot = await fetchClaudeSessionUsageSnapshot(ctx);
      if (sessionSnapshot) return sessionSnapshot;
      return {
        ...needsAuthSnapshot("claudeAgent", ctx.nowMs, SOURCE),
        detail:
          "No Claude usage credentials were found. A token supplied by a wrapper may support chats without access to usage. Sign in with `claude auth login` for this account to enable usage.",
      };
    }

    let inferenceOnlySnapshot: ReturnType<typeof buildSnapshot> | null = null;
    let lastErrorSnapshot: ServerProviderUsageSnapshot | null = null;
    // Set when a stored token was expired or rejected: only a session can still report usage.
    let storedTokenUnusable = false;

    for (const original of candidates) {
      if (!hasProfileScope(original)) {
        const planName = claudePlanName(original);
        inferenceOnlySnapshot = buildSnapshot({
          provider: "claudeAgent",
          nowMs: ctx.nowMs,
          status: "unsupported",
          source: SOURCE,
          detail:
            "This Claude login cannot report usage: its token lacks the user:profile scope. Tokens from `claude setup-token` can still be used for chats.",
          ...(planName ? { planName } : {}),
        });
        continue;
      }

      const activeCreds = original;
      if (isExpiredClaudeCreds(activeCreds, ctx.nowMs)) {
        storedTokenUnusable = true;
        continue;
      }

      // Inside an active rate-limit cooldown, skip only for the credential that originally hit it.
      const rateLimitKey = claudeCredentialCacheKey(ctx, activeCreds);
      const cooldownSnapshot = claudeRateLimit.serveDuringCooldown(rateLimitKey, ctx.nowMs);
      if (cooldownSnapshot) {
        return cooldownSnapshot;
      }

      try {
        const result = await fetchClaudeUsage(activeCreds.accessToken);
        if (isAuthFailureStatus(result.status)) {
          log.warn("claude usage request unauthorized; trying next source", {
            status: result.status,
            source: activeCreds.source.kind,
          });
          storedTokenUnusable = true;
          continue;
        }
        if (isRateLimitStatus(result.status)) {
          // Account/IP-level throttle: back off (respecting Retry-After) and keep the last values
          // instead of blanking. Trying the next credential would only earn more 429s.
          return claudeRateLimit.enterCooldown(
            claudeCredentialCacheKey(ctx, activeCreds),
            ctx.nowMs,
            parseRetryAfterMs(result.headers, ctx.nowMs),
          );
        }
        if (!result.ok) {
          log.warn("claude usage request failed", { status: result.status });
          lastErrorSnapshot = errorSnapshot(
            "claudeAgent",
            ctx.nowMs,
            SOURCE,
            `Claude usage request failed (${result.status}).`,
          );
          continue;
        }
        const planName = claudePlanName(activeCreds);
        const snapshot = parseClaudeUsage({
          json: result.json,
          nowMs: ctx.nowMs,
          ...(planName ? { planName } : {}),
        });
        claudeRateLimit.rememberLastGood(
          claudeCredentialCacheKey(ctx, activeCreds),
          snapshot,
          ctx.nowMs,
        );
        return snapshot;
      } catch (cause) {
        log.warn("claude usage endpoint unreachable", {
          message: cause instanceof Error ? cause.message : String(cause),
        });
        lastErrorSnapshot = errorSnapshot(
          "claudeAgent",
          ctx.nowMs,
          SOURCE,
          "Could not reach the Claude usage endpoint.",
        );
        continue;
      }
    }

    if (storedTokenUnusable) {
      const sessionSnapshot = await fetchClaudeSessionUsageSnapshot(ctx);
      if (sessionSnapshot) return sessionSnapshot;
    }

    return (
      inferenceOnlySnapshot ??
      lastErrorSnapshot ??
      needsAuthSnapshot("claudeAgent", ctx.nowMs, SOURCE)
    );
  },
};

function fetchClaudeUsage(accessToken: string) {
  return fetchJson({
    service: "provider-usage-claude",
    url: USAGE_URL,
    allowedOrigins: [new URL(USAGE_URL).origin],
    headers: {
      Authorization: `Bearer ${accessToken}`,
      Accept: "application/json",
      "Content-Type": "application/json",
      "anthropic-beta": "oauth-2025-04-20",
      "User-Agent": "claude-code/2.1.69",
    },
  });
}
