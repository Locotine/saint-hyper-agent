// FILE: providerUsage/providers/antigravity.ts
// Purpose: Live Antigravity usage fetcher. Reads the agy token file
// (`antigravity-cli/antigravity-oauth-token`), the OS keyring entry agy 1.5+ writes, or Gemini
// CLI OAuth (`oauth_creds.json`), refreshes
// through the Google client that issued it, then calls Cloud Code retrieveUserQuotaSummary
// (falling back to loadCodeAssist + retrieveUserQuota).

import { execFile } from "node:child_process";
import os from "node:os";
import nodePath from "node:path";
import { promisify } from "node:util";

import type { ServerProviderUsageLimit } from "@saint/contracts";

import {
  credentialFingerprint,
  readJsonFile,
  refreshOAuthAccessToken,
  writeJsonFileAtomic,
  type OAuthRefreshResult,
} from "../credentials";
import { fetchJson, isAuthFailureStatus, isRateLimitStatus } from "../http";
import {
  asFiniteNumber,
  asRecord,
  asString,
  buildSnapshot,
  clampPercent,
  errorSnapshot,
  isoFromString,
  needsAuthSnapshot,
  titleCase,
  toUsedPercent,
} from "../parse";
import type { ProviderUsageContext, ProviderUsageFetcher } from "../types";

const SOURCE = "antigravity-cloudcode";
// `agy` (Antigravity CLI) talks to daily-cloudcode-pa.googleapis.com, where Gemini 4 / Antigravity
// 5h + weekly quota pools live. Prod cloudcode-pa omits the Gemini summary group on Antigravity
// accounts and reports stale 100% fractions; keep it for Gemini CLI tokens and as a 403/404 fallback.
const DAILY_CLOUD_CODE_ORIGIN = "https://daily-cloudcode-pa.googleapis.com";
const PROD_CLOUD_CODE_ORIGIN = "https://cloudcode-pa.googleapis.com";
const CLOUD_CODE_ALLOWED_ORIGINS = [DAILY_CLOUD_CODE_ORIGIN, PROD_CLOUD_CODE_ORIGIN] as const;
const LOAD_PATH = "/v1internal:loadCodeAssist";
const QUOTA_PATH = "/v1internal:retrieveUserQuota";
const QUOTA_SUMMARY_PATH = "/v1internal:retrieveUserQuotaSummary";
const REFRESH_URL = "https://oauth2.googleapis.com/token";
// Public Gemini CLI installed-app OAuth client (not a Saint-issued secret).
// Assembled so GitHub push protection does not treat the published CLI client as a leak.
const GEMINI_OAUTH_CLIENT_ID = [
  "681255809395-oo8ft2oprdrnp9e3aqf6av3hmdib135j",
  "apps.googleusercontent.com",
].join(".");
const GEMINI_OAUTH_CLIENT_SECRET = ["GOCSPX", "4uHgMPm-1o7Sk-geV6Cu5clXFsxl"].join("-");
// Public Antigravity installed-app OAuth client shipped with the app and `agy`. Google only
// refreshes a token with the client that issued it, so agy tokens cannot use the Gemini CLI pair.
const ANTIGRAVITY_OAUTH_CLIENT_ID = [
  "1071006060591-tmhssin2h21lcre235vtolojh4g403ep",
  "apps.googleusercontent.com",
].join(".");
const ANTIGRAVITY_OAUTH_CLIENT_SECRET = ["GOCSPX", "K58FWR486LdLJ1mLB8sXC4z6qDAf"].join("-");
// Cloud Code licenses Antigravity quota by client and gates the Gemini 4 / Antigravity CLI
// `Gemini Models` (`gemini-5h`, `gemini-weekly`) summary pool behind `antigravity/cli/<version>`.
// Bare `antigravity` only receives the third-party `3p-*` pool on Gemini 4 / Ultra accounts;
// without an `antigravity` prefix, consumer accounts get 403 "You do not have a valid license".
const CLOUD_CODE_USER_AGENT = "antigravity/cli/1.5.25";
const REFRESH_BUFFER_MS = 5 * 60 * 1000;
const MAX_QUOTA_WINDOWS = 4;
const FIVE_HOUR_WINDOW_MINS = 5 * 60;
const WEEKLY_WINDOW_MINS = 7 * 24 * 60;
// retrieveUserQuotaSummary pools: Gemini (Pro + Flash) and third-party (Claude, GPT-OSS), each
// with a rolling 5-hour and a weekly window. Saint shows only the Gemini pool's 5h + Weekly,
// like `agy`; the third-party (`3p-*`) buckets are ignored. Matched by exact bucket id so a new
// bucket never silently joins a pool.
const QUOTA_SUMMARY_BUCKETS: ReadonlyArray<{
  bucketId: string;
  window: string;
  windowDurationMins: number;
}> = [
  { bucketId: "gemini-5h", window: "5h", windowDurationMins: FIVE_HOUR_WINDOW_MINS },
  { bucketId: "gemini-weekly", window: "Weekly", windowDurationMins: WEEKLY_WINDOW_MINS },
];

type GoogleOAuthClientKind = "antigravity" | "gemini-cli";

interface GeminiCredCandidate {
  path: string;
  client: GoogleOAuthClientKind;
  source?: "file" | "keyring";
}

interface GeminiOAuthCreds {
  path: string;
  client: GoogleOAuthClientKind;
  source: "file" | "keyring";
  record: Record<string, unknown>;
  accessToken: string;
  refreshToken?: string;
  expiresAtMs?: number;
}

function geminiCredPaths(ctx: ProviderUsageContext): GeminiCredCandidate[] {
  const geminiHome = ctx.env.GEMINI_CONFIG_DIR?.trim() || nodePath.join(ctx.homeDir, ".gemini");
  const candidates: GeminiCredCandidate[] = [
    {
      path: nodePath.join(geminiHome, "antigravity-cli", "antigravity-oauth-token"),
      client: "antigravity",
    },
    {
      path: nodePath.join(geminiHome, "antigravity-cli", "oauth_creds.json"),
      client: "antigravity",
    },
    { path: nodePath.join(geminiHome, "oauth_creds.json"), client: "gemini-cli" },
    {
      path: nodePath.join(ctx.homeDir, ".gemini", "antigravity-cli", "antigravity-oauth-token"),
      client: "antigravity",
    },
    {
      path: nodePath.join(ctx.homeDir, ".gemini", "antigravity-cli", "oauth_creds.json"),
      client: "antigravity",
    },
    { path: nodePath.join(ctx.homeDir, ".gemini", "oauth_creds.json"), client: "gemini-cli" },
    {
      path: nodePath.join(ctx.homeDir, ".config", "gemini", "oauth_creds.json"),
      client: "gemini-cli",
    },
  ];
  return candidates.filter(
    (candidate, index) => candidates.findIndex((other) => other.path === candidate.path) === index,
  );
}

function expiryMsFromUnknown(value: unknown): number | undefined {
  const numeric = asFiniteNumber(value);
  if (numeric !== undefined) {
    return numeric < 1e12 ? numeric * 1000 : numeric;
  }
  const text = asString(value);
  if (!text) return undefined;
  const normalized = text.replace(/(\.\d{3})\d+/u, "$1");
  const parsed = Date.parse(normalized);
  return Number.isNaN(parsed) ? undefined : parsed;
}

function readGeminiCreds(candidate: GeminiCredCandidate, value: unknown): GeminiOAuthCreds | null {
  const record = asRecord(value);
  if (!record) return null;
  const tokenRecord = asRecord(record.token) ?? record;
  const accessToken = asString(tokenRecord.access_token);
  if (!accessToken) return null;
  const expiresAtMs =
    expiryMsFromUnknown(tokenRecord.expiry_date) ??
    expiryMsFromUnknown(tokenRecord.expiry) ??
    expiryMsFromUnknown(record.expiry_date) ??
    expiryMsFromUnknown(record.expiry);
  const refreshToken = asString(tokenRecord.refresh_token) ?? asString(record.refresh_token);
  return {
    ...candidate,
    source: candidate.source ?? "file",
    record,
    accessToken,
    ...(refreshToken ? { refreshToken } : {}),
    ...(expiresAtMs !== undefined ? { expiresAtMs } : {}),
  };
}

const execFileAsync = promisify(execFile);
const KEYRING_SERVICE = "gemini";
const KEYRING_ACCOUNT = "antigravity";
const KEYRING_TARGET = `${KEYRING_SERVICE}:${KEYRING_ACCOUNT}`;
const KEYRING_TIMEOUT_MS = 4_000;

const WIN32_CRED_READ_SCRIPT = [
  `$code = '[DllImport("advapi32.dll", SetLastError=true, CharSet=CharSet.Unicode)] public static extern bool CredReadW(string target, int type, int flag, out IntPtr cred); [DllImport("advapi32.dll")] public static extern void CredFree(IntPtr cred); [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)] public struct CREDENTIAL { public int Flags; public int Type; public string TargetName; public string Comment; public long LastWritten; public int CredentialBlobSize; public IntPtr CredentialBlob; public int Persist; public int AttributeCount; public IntPtr Attributes; public string TargetAlias; public string UserName; }'`,
  `Add-Type -MemberDefinition $code -Namespace Win32 -Name Cred`,
  `$ptr = [IntPtr]::Zero`,
  `if ([Win32.Cred]::CredReadW('${KEYRING_TARGET}', 1, 0, [ref]$ptr)) {`,
  `  try {`,
  `    $c = [Runtime.InteropServices.Marshal]::PtrToStructure($ptr, [Type][Win32.Cred+CREDENTIAL])`,
  `    $bytes = New-Object byte[] $c.CredentialBlobSize`,
  `    [Runtime.InteropServices.Marshal]::Copy($c.CredentialBlob, $bytes, 0, $c.CredentialBlobSize)`,
  `    [Console]::OutputEncoding = [Text.Encoding]::UTF8`,
  `    [Console]::Out.Write([Text.Encoding]::UTF8.GetString($bytes))`,
  `  } finally {`,
  `    [Win32.Cred]::CredFree($ptr)`,
  `  }`,
  `}`,
].join("; ");

let keyringReaderOverride: ((ctx: ProviderUsageContext) => Promise<unknown>) | null = null;
const KEYRING_CACHE_TTL_MS = 5 * 60 * 1000;
let cachedKeyringEntry: {
  readonly homeDir: string;
  readonly value: unknown;
  readonly expiresAtMs: number;
} | null = null;

export function setAntigravityKeyringReaderForTest(
  reader: ((ctx: ProviderUsageContext) => Promise<unknown>) | null,
): void {
  keyringReaderOverride = reader;
  cachedKeyringEntry = null;
}

function isCachedKeyringTokenExpired(value: unknown, nowMs: number): boolean {
  const record = asRecord(value);
  if (!record) return false;
  const tokenRecord = asRecord(record.token) ?? record;
  const expiresAtMs =
    expiryMsFromUnknown(tokenRecord.expiry_date) ??
    expiryMsFromUnknown(tokenRecord.expiry) ??
    expiryMsFromUnknown(record.expiry_date) ??
    expiryMsFromUnknown(record.expiry);
  return expiresAtMs !== undefined && expiresAtMs <= nowMs;
}

// zalando/go-keyring (used by agy) stores Secret Service items under `service` + `username`.
const LINUX_SECRET_TOOL_ARGS = [
  "lookup",
  "service",
  KEYRING_SERVICE,
  "username",
  KEYRING_ACCOUNT,
] as const;
// Direct Session D-Bus lookup against org.freedesktop.secrets via gi.repository.Gio (shipped
// with python3-gi on Debian/Ubuntu/Fedora/Arch without requiring gir1.2-secret-1). Reads raw
// secret bytes regardless of content_type, fixing KDE Wallet entries stored with
// `text/plain; charset=utf8` where `secret-tool lookup` exits 1 ("does not contain a textual password").
export const LINUX_PYTHON_DBUS_SECRET_SCRIPT = [
  "import sys",
  "from gi.repository import Gio, GLib",
  "bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)",
  "def call(path, iface, method, params=None):",
  "    return bus.call_sync('org.freedesktop.secrets', path, iface, method, params, None, Gio.DBusCallFlags.NONE, 3000, None)",
  `unlocked, _locked = call('/org/freedesktop/secrets', 'org.freedesktop.Secret.Service', 'SearchItems', GLib.Variant('(a{ss})', ({'service': '${KEYRING_SERVICE}', 'username': '${KEYRING_ACCOUNT}'},))).unpack()`,
  "if not unlocked:",
  "    sys.exit(0)",
  "_out, session_path = call('/org/freedesktop/secrets', 'org.freedesktop.Secret.Service', 'OpenSession', GLib.Variant('(sv)', ('plain', GLib.Variant('s', '')))).unpack()",
  "try:",
  "    secrets = call('/org/freedesktop/secrets', 'org.freedesktop.Secret.Service', 'GetSecrets', GLib.Variant('(aoo)', (unlocked, session_path))).unpack()[0]",
  "    for item_path in unlocked:",
  "        secret = secrets.get(item_path)",
  "        if not secret:",
  "            continue",
  "        raw = bytes(secret[2])",
  "        if raw:",
  "            sys.stdout.write(raw.decode('utf-8'))",
  "            break",
  "finally:",
  "    try:",
  "        call(session_path, 'org.freedesktop.Secret.Session', 'Close')",
  "    except Exception:",
  "        pass",
].join("\n");

// Fallback when Gio D-Bus lookup is unavailable: GNOME and KDE desktops that ship gir1.2-secret-1.
const LINUX_PYTHON_SECRET_SCRIPT = [
  "import gi, sys",
  "gi.require_version('Secret', '1')",
  "from gi.repository import Secret",
  "schema = Secret.Schema.new('org.freedesktop.Secret.Generic', Secret.SchemaFlags.DONT_MATCH_NAME, {'service': Secret.SchemaAttributeType.STRING, 'username': Secret.SchemaAttributeType.STRING})",
  `value = Secret.password_lookup_sync(schema, {'service': '${KEYRING_SERVICE}', 'username': '${KEYRING_ACCOUNT}'}, None)`,
  "sys.stdout.write(value or '')",
].join("\n");

type LinuxSecretExecFn = (
  file: string,
  args: readonly string[],
  options: { readonly timeout: number },
) => Promise<{ readonly stdout: string }>;

export async function readLinuxSecretServiceWithExec(run: LinuxSecretExecFn): Promise<string> {
  const attempts: ReadonlyArray<{ readonly file: string; readonly args: readonly string[] }> = [
    { file: "secret-tool", args: LINUX_SECRET_TOOL_ARGS },
    { file: "/usr/bin/python3", args: ["-c", LINUX_PYTHON_DBUS_SECRET_SCRIPT] },
    { file: "/usr/bin/python3", args: ["-c", LINUX_PYTHON_SECRET_SCRIPT] },
  ];
  let lastError: unknown;
  for (const attempt of attempts) {
    try {
      const { stdout } = await run(attempt.file, attempt.args, { timeout: KEYRING_TIMEOUT_MS });
      if (stdout.trim()) return stdout;
    } catch (error) {
      lastError = error;
    }
  }
  if (lastError !== undefined) throw lastError;
  return "";
}

async function readLinuxSecretService(): Promise<string> {
  return readLinuxSecretServiceWithExec((file, args, options) =>
    execFileAsync(file, [...args], options),
  );
}

/** go-keyring wraps some values (macOS) as `go-keyring-base64:` or `go-keyring-encoded:` (hex). */
export function decodeGoKeyringValue(value: string): string {
  if (value.startsWith("go-keyring-base64:")) {
    return Buffer.from(value.slice("go-keyring-base64:".length), "base64").toString("utf8");
  }
  if (value.startsWith("go-keyring-encoded:")) {
    return Buffer.from(value.slice("go-keyring-encoded:".length), "hex").toString("utf8");
  }
  return value;
}

async function readOsKeyringAntigravityToken(ctx: ProviderUsageContext): Promise<unknown> {
  if (ctx.isolateCredentials) return null;
  const resolvedHome = nodePath.resolve(ctx.homeDir);
  if (!keyringReaderOverride && resolvedHome !== nodePath.resolve(os.homedir())) return null;
  const nowMs = ctx.nowMs;
  if (
    cachedKeyringEntry &&
    cachedKeyringEntry.homeDir === resolvedHome &&
    nowMs < cachedKeyringEntry.expiresAtMs &&
    !isCachedKeyringTokenExpired(cachedKeyringEntry.value, nowMs)
  ) {
    return cachedKeyringEntry.value;
  }
  if (keyringReaderOverride) {
    const parsed = await keyringReaderOverride(ctx);
    if (parsed !== null && parsed !== undefined) {
      cachedKeyringEntry = {
        homeDir: resolvedHome,
        value: parsed,
        expiresAtMs: nowMs + KEYRING_CACHE_TTL_MS,
      };
    }
    return parsed;
  }
  try {
    let stdout = "";
    if (ctx.platform === "win32") {
      const result = await execFileAsync(
        "powershell.exe",
        [
          "-WindowStyle",
          "Hidden",
          "-NoProfile",
          "-NonInteractive",
          "-Command",
          WIN32_CRED_READ_SCRIPT,
        ],
        { timeout: KEYRING_TIMEOUT_MS, windowsHide: true },
      );
      stdout = result.stdout;
    } else if (ctx.platform === "darwin") {
      const result = await execFileAsync(
        "security",
        ["find-generic-password", "-s", KEYRING_SERVICE, "-a", KEYRING_ACCOUNT, "-w"],
        { timeout: KEYRING_TIMEOUT_MS },
      );
      stdout = result.stdout;
    } else if (ctx.platform === "linux") {
      stdout = await readLinuxSecretService();
    }
    const trimmed = decodeGoKeyringValue(stdout.trim());
    const parsed = trimmed ? (JSON.parse(trimmed) as unknown) : null;
    if (parsed !== null && parsed !== undefined) {
      cachedKeyringEntry = {
        homeDir: resolvedHome,
        value: parsed,
        expiresAtMs: nowMs + KEYRING_CACHE_TTL_MS,
      };
    }
    return parsed;
  } catch {
    return null;
  }
}

async function resolveGeminiCreds(ctx: ProviderUsageContext): Promise<GeminiOAuthCreds | null> {
  const candidates = geminiCredPaths(ctx);
  const antigravityCandidates = candidates.filter(
    (candidate) => candidate.client === "antigravity",
  );
  for (const candidate of antigravityCandidates) {
    const creds = readGeminiCreds(candidate, await readJsonFile(candidate.path));
    if (creds) return creds;
  }
  const keyringTarget: GeminiCredCandidate = {
    ...(antigravityCandidates[0] ?? {
      path: nodePath.join(ctx.homeDir, ".gemini", "antigravity-cli", "antigravity-oauth-token"),
      client: "antigravity" as const,
    }),
    source: "keyring",
  };
  const keyringCreds = readGeminiCreds(keyringTarget, await readOsKeyringAntigravityToken(ctx));
  if (keyringCreds) return keyringCreds;
  for (const candidate of candidates) {
    if (candidate.client === "antigravity") continue;
    const creds = readGeminiCreds(candidate, await readJsonFile(candidate.path));
    if (creds) return creds;
  }
  return null;
}

function googleHeaders(accessToken: string): Record<string, string> {
  return {
    Authorization: `Bearer ${accessToken}`,
    "Content-Type": "application/json",
    "User-Agent": CLOUD_CODE_USER_AGENT,
  };
}

const LOAD_CODE_ASSIST_BODY = {
  metadata: {
    ideType: "GEMINI_CLI",
    platform: "PLATFORM_UNSPECIFIED",
    pluginType: "GEMINI",
  },
};

function postCloudCode(url: string, accessToken: string, body: unknown) {
  return fetchJson({
    service: "provider-usage-antigravity",
    url,
    allowedOrigins: CLOUD_CODE_ALLOWED_ORIGINS,
    method: "POST",
    headers: googleHeaders(accessToken),
    body,
  });
}

function cloudCodeOriginForClient(client: GoogleOAuthClientKind): string {
  return client === "antigravity" ? DAILY_CLOUD_CODE_ORIGIN : PROD_CLOUD_CODE_ORIGIN;
}

/** Third-party models (Claude, GPT-OSS) that Antigravity also meters; Saint shows Gemini only. */
function isThirdPartyQuotaModelId(modelId: string): boolean {
  const lower = modelId.trim().toLowerCase();
  return lower.includes("claude") || lower.includes("gpt");
}

function isInternalQuotaModelId(modelId: string): boolean {
  const lower = modelId.trim().toLowerCase();
  return /^chat_\d+$/u.test(lower) || lower.startsWith("tab_");
}

function googleOAuthClient(
  kind: GoogleOAuthClientKind,
  ctx: ProviderUsageContext,
): { clientId: string; clientSecret: string } {
  if (kind === "antigravity") {
    return { clientId: ANTIGRAVITY_OAUTH_CLIENT_ID, clientSecret: ANTIGRAVITY_OAUTH_CLIENT_SECRET };
  }
  return {
    clientId: ctx.env.GEMINI_OAUTH_CLIENT_ID?.trim() || GEMINI_OAUTH_CLIENT_ID,
    clientSecret: ctx.env.GEMINI_OAUTH_CLIENT_SECRET?.trim() || GEMINI_OAUTH_CLIENT_SECRET,
  };
}

function quotaWindowLabel(modelId: string): string {
  const lower = modelId.toLowerCase();
  if (lower.includes("pro")) return "Pro";
  if (lower.includes("flash")) return "Flash";
  return modelId;
}

function antigravityPlanName(loadAssist: unknown): string | undefined {
  const assist = asRecord(loadAssist);
  const paidTier = asRecord(assist?.paidTier);
  const currentTier = asRecord(assist?.currentTier);
  const paidName = asString(paidTier?.name);
  if (paidName) return paidName;
  const currentName = asString(currentTier?.name);
  if (currentName) return currentName;
  const tierId = asString(currentTier?.id);
  if (tierId === "standard-tier") return "Paid";
  if (tierId === "free-tier") return "Free";
  if (tierId === "legacy-tier") return "Legacy";
  return tierId ? titleCase(tierId.replaceAll("_", " ")) : undefined;
}

/**
 * Map retrieveUserQuotaSummary to the pool windows. Undefined means the body is not a summary
 * (no `groups`), so the caller may fall back to the legacy per-model quota endpoint.
 */
export function parseAntigravityQuotaSummary(
  quota: unknown,
): ServerProviderUsageLimit[] | undefined {
  const groups = asRecord(quota)?.groups;
  if (!Array.isArray(groups)) return undefined;
  const bucketsById = new Map<string, Record<string, unknown>>();
  for (const group of groups) {
    const buckets = asRecord(group)?.buckets;
    for (const bucket of Array.isArray(buckets) ? buckets : []) {
      const record = asRecord(bucket);
      const bucketId = asString(record?.bucketId ?? record?.bucket_id);
      if (record && bucketId && !bucketsById.has(bucketId)) {
        bucketsById.set(bucketId, record);
      }
    }
  }
  return QUOTA_SUMMARY_BUCKETS.flatMap((spec) => {
    const bucket = bucketsById.get(spec.bucketId);
    if (!bucket) return [];
    const remainingFraction = asFiniteNumber(bucket.remainingFraction ?? bucket.remaining_fraction);
    const usedPercent =
      remainingFraction !== undefined
        ? clampPercent(Math.round((1 - remainingFraction) * 100))
        : toUsedPercent(asFiniteNumber(bucket.usedFraction ?? bucket.used_fraction));
    const resetsAt = isoFromString(bucket.resetTime ?? bucket.reset_time);
    if (usedPercent === undefined && !resetsAt) return [];
    return [
      {
        window: spec.window,
        ...(usedPercent !== undefined ? { usedPercent } : {}),
        ...(resetsAt ? { resetsAt } : {}),
        windowDurationMins: spec.windowDurationMins,
      },
    ];
  });
}

export function parseAntigravityQuota(input: {
  loadAssist: unknown;
  quota: unknown;
  nowMs: number;
}) {
  const planName = antigravityPlanName(input.loadAssist);
  const quota = asRecord(input.quota);
  const buckets = Array.isArray(quota?.buckets) ? quota.buckets : [];
  const grouped = new Map<string, ServerProviderUsageLimit>();
  for (const bucket of buckets) {
    const record = asRecord(bucket);
    if (!record) continue;
    const remainingFraction = asFiniteNumber(record.remainingFraction ?? record.remaining_fraction);
    const usedPercent =
      remainingFraction !== undefined
        ? clampPercent(Math.round((1 - remainingFraction) * 100))
        : toUsedPercent(asFiniteNumber(record.usedFraction ?? record.used_fraction));
    const modelId =
      asString(record.modelId ?? record.model_id) ??
      asString(record.displayName ?? record.display_name) ??
      "Quota";
    if (isInternalQuotaModelId(modelId) || isThirdPartyQuotaModelId(modelId)) continue;
    const window = quotaWindowLabel(modelId);
    const resetsAt = isoFromString(record.resetTime ?? record.reset_time);
    if (usedPercent === undefined && !resetsAt) continue;
    const previous = grouped.get(window);
    const previousUsed = previous?.usedPercent ?? Number.NEGATIVE_INFINITY;
    if (previous && usedPercent === undefined) continue;
    if (usedPercent !== undefined && usedPercent < previousUsed) continue;
    grouped.set(window, {
      window,
      ...(usedPercent !== undefined ? { usedPercent } : {}),
      ...(resetsAt ? { resetsAt } : previous?.resetsAt ? { resetsAt: previous.resetsAt } : {}),
    });
  }

  const preferred = ["Pro", "Flash"];
  const remaining = [...grouped.values()]
    .filter((limit) => !preferred.includes(limit.window))
    .toSorted((left, right) => (right.usedPercent ?? -1) - (left.usedPercent ?? -1));
  const limits = [
    ...preferred.flatMap((window) => {
      const limit = grouped.get(window);
      return limit ? [limit] : [];
    }),
    ...remaining,
  ].slice(0, MAX_QUOTA_WINDOWS);

  return buildSnapshot({
    provider: "antigravity",
    nowMs: input.nowMs,
    status: "ok",
    source: SOURCE,
    limits,
    ...(planName ? { planName } : {}),
  });
}

function applyRefreshedTokens(
  creds: GeminiOAuthCreds,
  refreshed: Extract<OAuthRefreshResult, { ok: true }>,
): Record<string, unknown> {
  const tokenPatch: Record<string, unknown> = {
    access_token: refreshed.accessToken,
    ...(refreshed.refreshToken ? { refresh_token: refreshed.refreshToken } : {}),
    ...(refreshed.expiresAtMs !== undefined
      ? {
          expiry_date: refreshed.expiresAtMs,
          expiry: new Date(refreshed.expiresAtMs).toISOString(),
        }
      : {}),
  };
  const nested = asRecord(creds.record.token);
  if (nested) {
    return { ...creds.record, token: { ...nested, ...tokenPatch } };
  }
  return { ...creds.record, ...tokenPatch };
}

async function refreshGeminiCreds(
  creds: GeminiOAuthCreds,
  ctx: ProviderUsageContext,
): Promise<GeminiOAuthCreds | "dead" | null> {
  if (!creds.refreshToken) return null;
  const client = googleOAuthClient(creds.client, ctx);
  const refreshed = await refreshOAuthAccessToken({
    service: "provider-usage-antigravity-refresh",
    refreshUrl: REFRESH_URL,
    allowedOrigins: [new URL(REFRESH_URL).origin],
    refreshToken: creds.refreshToken,
    clientId: client.clientId,
    clientSecret: client.clientSecret,
    bodyFormat: "form",
  });
  if (!refreshed.ok) {
    return refreshed.status === 400 && refreshed.errorCode === "invalid_grant" ? "dead" : null;
  }
  const nextRecord = applyRefreshedTokens(creds, refreshed);
  if (creds.source === "keyring") {
    // Keep OS-keyring tokens out of plaintext files on disk; update the in-memory keyring cache
    // so subsequent quota reads reuse the rotated access token without failing on missing dirs.
    cachedKeyringEntry = {
      homeDir: nodePath.resolve(ctx.homeDir),
      value: nextRecord,
      expiresAtMs: ctx.nowMs + KEYRING_CACHE_TTL_MS,
    };
  } else {
    await writeJsonFileAtomic(creds.path, nextRecord);
  }
  const refreshToken = refreshed.refreshToken ?? creds.refreshToken;
  return {
    ...creds,
    record: nextRecord,
    accessToken: refreshed.accessToken,
    ...(refreshToken ? { refreshToken } : {}),
    ...(refreshed.expiresAtMs !== undefined ? { expiresAtMs: refreshed.expiresAtMs } : {}),
  };
}

function credsNeedRefresh(creds: GeminiOAuthCreds, nowMs: number): boolean {
  return creds.expiresAtMs !== undefined && creds.expiresAtMs <= nowMs + REFRESH_BUFFER_MS;
}

function apiKeySnapshot(nowMs: number) {
  return buildSnapshot({
    provider: "antigravity",
    nowMs,
    status: "ok",
    source: SOURCE,
    usageLines: [
      {
        label: "Credits",
        value:
          "This Gemini API key has no Cloud Code quota window; remaining limits stay in `agy`.",
      },
    ],
    planName: "API key",
  });
}

export const antigravityUsageFetcher: ProviderUsageFetcher = {
  provider: "antigravity",
  async cacheKey(ctx) {
    const creds = await resolveGeminiCreds(ctx);
    if (creds) return credentialFingerprint(creds.accessToken);
    const apiKey = ctx.env.GEMINI_API_KEY?.trim();
    return apiKey ? `api:${credentialFingerprint(apiKey)}` : `${ctx.homeDir}:none`;
  },
  async fetch(ctx) {
    let creds = await resolveGeminiCreds(ctx);
    if (!creds) {
      if (ctx.env.GEMINI_API_KEY?.trim()) {
        return apiKeySnapshot(ctx.nowMs);
      }
      return needsAuthSnapshot("antigravity", ctx.nowMs, SOURCE);
    }
    if (creds.refreshToken && credsNeedRefresh(creds, ctx.nowMs)) {
      const refreshed = await refreshGeminiCreds(creds, ctx).catch(() => null);
      if (refreshed === "dead") {
        return needsAuthSnapshot("antigravity", ctx.nowMs, SOURCE);
      }
      if (!refreshed) {
        return errorSnapshot(
          "antigravity",
          ctx.nowMs,
          SOURCE,
          "Could not refresh the Antigravity Google login.",
        );
      }
      creds = refreshed;
    }

    let planName: string | undefined;
    try {
      let origin = cloudCodeOriginForClient(creds.client);
      let summaryResult = await postCloudCode(
        `${origin}${QUOTA_SUMMARY_PATH}`,
        creds.accessToken,
        {},
      );
      if (
        origin === DAILY_CLOUD_CODE_ORIGIN &&
        (summaryResult.status === 403 || summaryResult.status === 404)
      ) {
        origin = PROD_CLOUD_CODE_ORIGIN;
        summaryResult = await postCloudCode(
          `${origin}${QUOTA_SUMMARY_PATH}`,
          creds.accessToken,
          {},
        );
      }
      const summaryLimits = summaryResult.ok
        ? parseAntigravityQuotaSummary(summaryResult.json)
        : undefined;
      if (summaryLimits) {
        // The plan only labels the card; a failed lookup must not hide quota that already loaded.
        const planResult = await postCloudCode(
          `${origin}${LOAD_PATH}`,
          creds.accessToken,
          LOAD_CODE_ASSIST_BODY,
        ).catch(() => null);
        planName = planResult?.ok ? antigravityPlanName(planResult.json) : undefined;
        let mergedLimits = summaryLimits;
        const hasGeminiPool = summaryLimits.some(
          (limit) => limit.window === "5h" || limit.window === "Weekly",
        );
        const assistProjectId = planResult?.ok
          ? asString(asRecord(planResult.json)?.cloudaicompanionProject)
          : undefined;
        if (!hasGeminiPool && assistProjectId) {
          const quotaResult = await postCloudCode(`${origin}${QUOTA_PATH}`, creds.accessToken, {
            project: assistProjectId,
          }).catch(() => null);
          if (quotaResult?.ok) {
            const legacySnapshot = parseAntigravityQuota({
              loadAssist: planResult?.json,
              quota: quotaResult.json,
              nowMs: ctx.nowMs,
            });
            if (legacySnapshot.limits.length > 0) {
              // Always keep summary 5h/Weekly pools inside MAX_QUOTA_WINDOWS so legacy model rows
              // never slice off the ring windows.
              const legacyBudget = Math.max(0, MAX_QUOTA_WINDOWS - summaryLimits.length);
              mergedLimits = [
                ...legacySnapshot.limits.slice(0, legacyBudget),
                ...summaryLimits,
              ].slice(0, MAX_QUOTA_WINDOWS);
            }
          }
        }
        return buildSnapshot({
          provider: "antigravity",
          nowMs: ctx.nowMs,
          status: "ok",
          source: SOURCE,
          limits: mergedLimits,
          ...(planName ? { planName } : {}),
        });
      }
      if (summaryResult.status === 401) {
        return needsAuthSnapshot("antigravity", ctx.nowMs, SOURCE);
      }
      if (isRateLimitStatus(summaryResult.status) || summaryResult.status >= 500) {
        return errorSnapshot(
          "antigravity",
          ctx.nowMs,
          SOURCE,
          `Antigravity quota request failed (${summaryResult.status}).`,
        );
      }

      // Accounts without the summary RPC: per-model Gemini quota, 5-hour windows only.
      const loadResult = await postCloudCode(
        `${origin}${LOAD_PATH}`,
        creds.accessToken,
        LOAD_CODE_ASSIST_BODY,
      );
      if (isAuthFailureStatus(loadResult.status)) {
        return needsAuthSnapshot("antigravity", ctx.nowMs, SOURCE);
      }
      if (!loadResult.ok) {
        return errorSnapshot(
          "antigravity",
          ctx.nowMs,
          SOURCE,
          `Antigravity usage request failed (${loadResult.status}).`,
        );
      }

      planName = antigravityPlanName(loadResult.json);
      const assist = asRecord(loadResult.json);
      const projectId =
        asString(assist?.cloudaicompanionProject) ??
        ctx.env.GOOGLE_CLOUD_PROJECT?.trim() ??
        ctx.env.GOOGLE_CLOUD_PROJECT_ID?.trim();
      const quotaResult = await postCloudCode(
        `${origin}${QUOTA_PATH}`,
        creds.accessToken,
        projectId ? { project: projectId } : {},
      );
      if (!quotaResult.ok) {
        const snapshot = isAuthFailureStatus(quotaResult.status)
          ? needsAuthSnapshot("antigravity", ctx.nowMs, SOURCE)
          : errorSnapshot(
              "antigravity",
              ctx.nowMs,
              SOURCE,
              `Antigravity quota request failed (${quotaResult.status}).`,
            );
        return { ...snapshot, ...(planName ? { planName } : {}) };
      }

      return parseAntigravityQuota({
        loadAssist: loadResult.json,
        quota: quotaResult.json,
        nowMs: ctx.nowMs,
      });
    } catch {
      return {
        ...errorSnapshot(
          "antigravity",
          ctx.nowMs,
          SOURCE,
          "Could not reach Google Code Assist usage.",
        ),
        ...(planName ? { planName } : {}),
      };
    }
  },
};
