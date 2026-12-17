#!/usr/bin/env node
/**
 * Daily upstream scanner for `Emanuele-web04/synara`.
 *
 * - First run (no checkpoint issue found for the upstream repo): scans from the
 *   Saint fork/rename baseline (`INITIAL_FORK_SINCE`, right after v1.0.9 / PR #2006)
 *   up to the current time.
 * - Subsequent runs (checkpoint exists): scans the last 24 hours (or from the
 *   last checkpoint if a scheduled run was slightly delayed, capped at 7 days).
 * - Classifies Core & Security merged PRs and direct default-branch commits,
 *   deduplicates against previously logged `upstream-sync` issues, and opens
 *   (or appends to) a daily digest GitHub issue with an embedded checkpoint
 *   marker for the next run.
 *
 * Designed to run with Node.js 24+ built-ins (no npm install required).
 */

import { appendFileSync } from "node:fs";

const UPSTREAM_REPO = (process.env.UPSTREAM_REPO ?? "Emanuele-web04/synara").trim();
const TARGET_REPO = (
  process.env.TARGET_REPO ??
  process.env.GITHUB_REPOSITORY ??
  "Locotine/saint-hyper-agent"
).trim();
const GITHUB_TOKEN = (process.env.GITHUB_TOKEN ?? process.env.GH_TOKEN ?? "").trim();
// Right after PR #2006 (2026-10-25T21:47:19Z), the last upstream commit included in Saint v1.0.10.
const INITIAL_FORK_SINCE = (process.env.INITIAL_FORK_SINCE ?? "2026-10-25T21:47:20Z").trim();
const EXPLICIT_SINCE_ISO = (process.env.SINCE_ISO ?? "").trim();
const EXPLICIT_LOOKBACK_HOURS_RAW = (process.env.LOOKBACK_HOURS ?? "").trim();
const DEFAULT_SUBSEQUENT_LOOKBACK_HOURS = 24;
const MAX_CHECKPOINT_CATCHUP_DAYS = 7;
const DRY_RUN = /^(?:1|true|yes)$/i.test(process.env.DRY_RUN ?? "");
const CORE_AND_SECURITY_ONLY = /^(?:1|true|yes)$/i.test(process.env.CORE_AND_SECURITY_ONLY ?? "");
const LABEL_NAME = "upstream-sync";
const MAX_PR_FILE_LOOKUPS = 60;
const MAX_SEARCH_PAGES = 5;
const MAX_COMMIT_PAGES = 10;
const MAX_BODY_CHARS = 60_000;

type CategoryId = "security" | "core" | "performance" | "bugfix" | "idea";
type Priority = "high" | "medium" | "low";

interface CategoryMeta {
  readonly id: CategoryId;
  readonly heading: string;
  readonly shortLabel: string;
}

const CATEGORIES: ReadonlyArray<CategoryMeta> = [
  { id: "security", heading: "### 🔒 Security & Sandbox", shortLabel: "Security" },
  { id: "core", heading: "### 🔧 Core & Architecture", shortLabel: "Core" },
  {
    id: "performance",
    heading: "### ⚡ Performance & Reliability",
    shortLabel: "Perf / Reliability",
  },
  { id: "bugfix", heading: "### 🐛 Bug Fixes", shortLabel: "Bug Fix" },
  { id: "idea", heading: "### ✨ Features & Product Ideas", shortLabel: "Feature / Idea" },
];

interface UpstreamItem {
  readonly kind: "pr" | "commit";
  readonly id: string;
  readonly prNumber: number | null;
  readonly sha: string | null;
  readonly title: string;
  readonly url: string;
  readonly author: string;
  readonly timestamp: string;
  readonly summary: string | null;
  readonly files: ReadonlyArray<string>;
  readonly labels: ReadonlyArray<string>;
  readonly category: CategoryId;
  readonly priority: Priority;
  readonly saintAreas: ReadonlyArray<string>;
}

interface GitHubSearchIssueItem {
  readonly number: number;
  readonly title: string;
  readonly html_url: string;
  readonly body: string | null;
  readonly user: { readonly login?: string } | null;
  readonly labels: ReadonlyArray<{ readonly name?: string }>;
  readonly closed_at: string | null;
  readonly updated_at: string;
  readonly pull_request?: { readonly merged_at?: string | null };
}

interface GitHubCommitItem {
  readonly sha: string;
  readonly html_url: string;
  readonly commit: {
    readonly message: string;
    readonly author?: { readonly name?: string; readonly date?: string } | null;
  };
  readonly author?: { readonly login?: string } | null;
}

interface GitHubRepoInfo {
  readonly default_branch?: string;
}

interface GitHubPullFile {
  readonly filename: string;
}

interface GitHubIssue {
  readonly number: number;
  readonly title: string;
  readonly state: string;
  readonly body: string | null;
  readonly html_url: string;
  readonly created_at: string;
}

const BOT_LOGIN_RE = /(?:\[bot\]$|^dependabot|^renovate|^github-actions|^vercel|^changeset-bot)/i;
const NOISE_TITLE_RE =
  /^(?:chore\((?:release|deps|version)\)|chore:\s*(?:release|bump|update\s+(?:lockfile|snapshots|changelog))|release\s+v?\d|bump\s+version|merge\s+(?:pull request|branch)|docs(?:\([^)]*\))?:\s*(?:typo|readme|changelog))/i;

const SECURITY_RE =
  /\b(?:security|vulnerab|sandbox|auth(?:entication|orization)?|token|secret|credential|symlink|traversal|xss|ssrf|csrf|csp|injection|(?:sandbox|container|shell|path|html|command)[\s-]+escape|redact|permission|approval|untrusted)\b/i;
const CORE_RE =
  /\b(?:core|server|orchestrat|runtime|protocol|rpc|websocket|ws\b|acp|codex|claude|provider|adapter|session|persistence|sqlite|migration|checkpoint|worktree|git\b|pty|daemon|process|teardown|lifecycle|reconnect|recovery|stream(?:ing)?|queue|steer|interrupt|contract|shared|mcp|gateway|ssh|device(?:s)?)\b/i;
const PERF_RE =
  /\b(?:perf(?:ormance)?|optimi[sz]|memory|leak|race|deadlock|hang|freeze|lag|latency|cache|virtualiz|debounce|throttle|batch|timeout|backoff|stall|flaky|reliab|stabil|fast(?:er)?|cpu|ram|throughput|coalesc|dedup)\b/i;
const BUGFIX_RE =
  /^(?:fix|bug|hotfix|revert)\b|\b(?:fix(?:es|ed)?|bug|crash|panic|regression|broken|fail(?:s|ed|ing)?|error|corrupt|prevent|guard|handle\s+edge)\b/i;

function githubHeaders(): Record<string, string> {
  const headers: Record<string, string> = {
    Accept: "application/vnd.github+json",
    "User-Agent": "saint-hyper-agent-upstream-sync",
    "X-GitHub-Api-Version": "2022-11-28",
  };
  if (GITHUB_TOKEN) {
    headers.Authorization = `Bearer ${GITHUB_TOKEN}`;
  }
  return headers;
}

async function ghFetchJson<T>(url: string, init?: RequestInit): Promise<T> {
  const response = await fetch(url, {
    ...init,
    headers: {
      ...githubHeaders(),
      ...(init?.headers ?? {}),
    },
  });
  if (!response.ok) {
    const body = await response.text().catch(() => "");
    throw new Error(`GitHub API ${response.status} for ${url}: ${body.slice(0, 300)}`);
  }
  return (await response.json()) as T;
}

function getVietnamDateString(date: Date): string {
  // UTC+7 (Asia/Ho_Chi_Minh)
  const vnMs = date.getTime() + 7 * 60 * 60 * 1000;
  return new Date(vnMs).toISOString().slice(0, 10);
}

function toIsoSeconds(date: Date): string {
  return date.toISOString().replace(/\.\d{3}Z$/, "Z");
}

function escapeRegExp(value: string): string {
  return value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function buildCheckpointMarker(checkedAtIso: string): string {
  return `<!-- upstream-sync-checkpoint: repo=${UPSTREAM_REPO} checked_at=${checkedAtIso} -->`;
}

function extractCheckpointIso(text: string): string | null {
  const re = new RegExp(
    `<!--\\s*upstream-sync-checkpoint:\\s*repo=${escapeRegExp(UPSTREAM_REPO)}\\s+checked_at=([^\\s]+)\\s*-->`,
    "g",
  );
  let latestMs = -1;
  let latestIso: string | null = null;
  for (const match of text.matchAll(re)) {
    const candidate = match[1];
    if (!candidate) continue;
    const ms = Date.parse(candidate);
    if (Number.isFinite(ms) && ms > latestMs) {
      latestMs = ms;
      latestIso = toIsoSeconds(new Date(ms));
    }
  }
  return latestIso;
}

/**
 * Sanitizes external untrusted text for safe Markdown embedding in GitHub issues:
 * strips HTML tags, neutralizes @mentions so random users aren't pinged, and
 * neutralizes bare `#123` refs so they don't auto-link local Saint issues.
 */
function sanitizeUntrustedText(raw: string): string {
  return raw
    .replace(/<!--[\s\S]*?-->/g, "")
    .replace(/<[^>]+>/g, "")
    .replace(/(^|[\s(])@([a-zA-Z0-9-]{1,39})/g, "$1`@$2`")
    .replace(/(^|[\s(])#(\d+)\b/g, "$1`#$2`")
    .replace(/\r\n/g, "\n")
    .trim();
}

function extractShortSummary(body: string | null): string | null {
  if (!body) return null;
  const cleaned = sanitizeUntrustedText(body)
    .replace(/```[\s\S]*?```/g, "")
    .split("\n")
    .map((line) => line.trim())
    .filter(
      (line) =>
        line.length > 0 &&
        !line.startsWith("#") &&
        !line.startsWith("|") &&
        !line.startsWith("---") &&
        !line.startsWith("![") &&
        !/^(?:fixes|closes|resolves|co-authored-by|signed-off-by)\b/i.test(line),
    );
  if (cleaned.length === 0) return null;
  const joined = cleaned.slice(0, 2).join(" ");
  return joined.length > 220 ? `${joined.slice(0, 217).trimEnd()}…` : joined;
}

function mapSaintAreas(files: ReadonlyArray<string>, title: string): ReadonlyArray<string> {
  const areas = new Set<string>();
  const combined = `${title}\n${files.join("\n")}`;
  if (
    /(?:apps\/server|server\/|\bserver\b|\bprovider\b|\borchestrat|\bacp\b|\bcodex\b|\bclaude\b)/i.test(
      combined,
    )
  ) {
    areas.add("apps/server");
  }
  if (
    /(?:apps\/web|web\/|\bcomposer\b|\btranscript\b|\bsidebar\b|\bdiff\b|\beditor\b|\bterminal\b|\bui\b)/i.test(
      combined,
    )
  ) {
    areas.add("apps/web");
  }
  if (/(?:packages\/contracts|contracts\/|\bschema\b|\bprotocol\b|\bipc\b)/i.test(combined)) {
    areas.add("packages/contracts");
  }
  if (/(?:packages\/shared|shared\/|\bwindows\b|\bprocess\b|\bplatform\b)/i.test(combined)) {
    areas.add("packages/shared");
  }
  if (
    /(?:apps\/desktop|desktop\/|\btauri\b|\belectron\b|\bpty\b|\bssh\b|\bupdater\b)/i.test(combined)
  ) {
    areas.add("apps/desktop-rust");
  }
  return [...areas];
}

const CORE_PATH_RE =
  /^(?:apps\/server|apps\/desktop|packages\/contracts|packages\/shared|packages\/provider)/i;
const UI_ONLY_SCOPE_RE =
  /^(?:fix|feat|refactor|perf|chore)\((?:web|mobile|ui|i18n|css|docs|marketing)\)/i;

function classifyItem(input: {
  readonly title: string;
  readonly body: string | null;
  readonly files: ReadonlyArray<string>;
  readonly labels: ReadonlyArray<string>;
}): { readonly category: CategoryId; readonly priority: Priority } {
  const text = `${input.title}\n${input.labels.join(" ")}\n${input.files.join(" ")}\n${(input.body ?? "").slice(0, 500)}`;
  const hasFileList = input.files.length > 0;
  const touchesCorePath = input.files.some((file) => CORE_PATH_RE.test(file));
  const isUiOnlyTitle = UI_ONLY_SCOPE_RE.test(input.title);

  if (SECURITY_RE.test(input.title) || input.labels.some((l) => /security/i.test(l))) {
    return { category: "security", priority: "high" };
  }
  if (touchesCorePath || (!hasFileList && !isUiOnlyTitle && CORE_RE.test(input.title))) {
    const isHighImpact =
      BUGFIX_RE.test(input.title) ||
      PERF_RE.test(text) ||
      SECURITY_RE.test(text) ||
      /\b(?:server|acp|codex|claude|provider|orchestrat|sqlite|migration|worktree|ssh|mcp|pty|reconnect|recovery)\b/i.test(
        input.title,
      );
    return {
      category: "core",
      priority: isHighImpact ? "high" : "medium",
    };
  }
  if (PERF_RE.test(input.title) || input.labels.some((l) => /perf/i.test(l))) {
    return { category: "performance", priority: "medium" };
  }
  if (BUGFIX_RE.test(input.title) || input.labels.some((l) => /bug/i.test(l))) {
    return { category: "bugfix", priority: "medium" };
  }
  return { category: "idea", priority: /^feat\b/i.test(input.title) ? "medium" : "low" };
}

function isNoiseItem(title: string, author: string, labels: ReadonlyArray<string>): boolean {
  if (SECURITY_RE.test(title) || labels.some((l) => /security/i.test(l))) {
    return false;
  }
  if (BOT_LOGIN_RE.test(author)) {
    return true;
  }
  if (NOISE_TITLE_RE.test(title.trim())) {
    return true;
  }
  return false;
}

async function fetchPreviouslySeen(): Promise<{
  readonly seenPrNumbers: Set<number>;
  readonly seenCommitShas: Set<string>;
  readonly existingTodayIssue: GitHubIssue | null;
  readonly lastCheckpointIso: string | null;
  readonly todayDateStr: string;
}> {
  const todayDateStr = getVietnamDateString(new Date());
  const seenPrNumbers = new Set<number>();
  const seenCommitShas = new Set<string>();
  let existingTodayIssue: GitHubIssue | null = null;
  let lastCheckpointIso: string | null = null;
  let lastCheckpointMs = -1;

  const noteCheckpoint = (iso: string | null) => {
    if (!iso) return;
    const ms = Date.parse(iso);
    if (Number.isFinite(ms) && ms > lastCheckpointMs) {
      lastCheckpointMs = ms;
      lastCheckpointIso = toIsoSeconds(new Date(ms));
    }
  };

  if (!GITHUB_TOKEN && DRY_RUN) {
    return {
      seenPrNumbers,
      seenCommitShas,
      existingTodayIssue,
      lastCheckpointIso,
      todayDateStr,
    };
  }

  try {
    const issues = await ghFetchJson<GitHubIssue[]>(
      `https://api.github.com/repos/${TARGET_REPO}/issues?labels=${encodeURIComponent(LABEL_NAME)}&state=all&sort=created&direction=desc&per_page=50`,
    );
    const prUrlRe = new RegExp(`github\\.com/${escapeRegExp(UPSTREAM_REPO)}/pull/(\\d+)`, "g");
    const commitUrlRe = new RegExp(
      `github\\.com/${escapeRegExp(UPSTREAM_REPO)}/commit/([0-9a-f]{7,40})`,
      "g",
    );

    for (const issue of issues) {
      const isForThisUpstream = issue.title.includes(UPSTREAM_REPO);
      if (
        existingTodayIssue === null &&
        issue.state === "open" &&
        isForThisUpstream &&
        issue.title.includes(todayDateStr)
      ) {
        existingTodayIssue = issue;
      }
      const body = issue.body ?? "";
      noteCheckpoint(extractCheckpointIso(body));
      if (isForThisUpstream && lastCheckpointIso === null) {
        noteCheckpoint(issue.created_at);
      }
      for (const m of body.matchAll(prUrlRe)) {
        seenPrNumbers.add(Number.parseInt(m[1]!, 10));
      }
      for (const m of body.matchAll(commitUrlRe)) {
        seenCommitShas.add(m[1]!.slice(0, 7));
      }
      if (existingTodayIssue && issue.number === existingTodayIssue.number) {
        const comments = await ghFetchJson<Array<{ readonly body?: string | null }>>(
          `https://api.github.com/repos/${TARGET_REPO}/issues/${issue.number}/comments?per_page=50`,
        ).catch(() => []);
        for (const comment of comments) {
          const cBody = comment.body ?? "";
          noteCheckpoint(extractCheckpointIso(cBody));
          for (const m of cBody.matchAll(prUrlRe)) {
            seenPrNumbers.add(Number.parseInt(m[1]!, 10));
          }
          for (const m of cBody.matchAll(commitUrlRe)) {
            seenCommitShas.add(m[1]!.slice(0, 7));
          }
        }
      }
    }
  } catch (error) {
    if (!DRY_RUN) {
      throw error;
    }
    console.warn("Warning: could not fetch existing issues in dry-run mode:", error);
  }

  return {
    seenPrNumbers,
    seenCommitShas,
    existingTodayIssue,
    lastCheckpointIso,
    todayDateStr,
  };
}

function resolveScanWindow(input: {
  readonly now: Date;
  readonly lastCheckpointIso: string | null;
}): { readonly sinceIso: string; readonly modeDescription: string } {
  const { now, lastCheckpointIso } = input;
  if (EXPLICIT_SINCE_ISO) {
    const parsed = Date.parse(EXPLICIT_SINCE_ISO);
    if (!Number.isFinite(parsed)) {
      throw new Error(`Invalid SINCE_ISO timestamp: "${EXPLICIT_SINCE_ISO}"`);
    }
    return {
      sinceIso: toIsoSeconds(new Date(parsed)),
      modeDescription: "manual `since_iso` override",
    };
  }
  if (EXPLICIT_LOOKBACK_HOURS_RAW) {
    const hours = Math.max(
      1,
      Math.min(24 * 365, Number.parseInt(EXPLICIT_LOOKBACK_HOURS_RAW, 10) || 24),
    );
    return {
      sinceIso: toIsoSeconds(new Date(now.getTime() - hours * 60 * 60 * 1000)),
      modeDescription: `manual ${hours}h lookback`,
    };
  }
  if (lastCheckpointIso !== null) {
    const twentyFourHoursAgoMs = now.getTime() - DEFAULT_SUBSEQUENT_LOOKBACK_HOURS * 60 * 60 * 1000;
    const maxCatchupFloorMs = now.getTime() - MAX_CHECKPOINT_CATCHUP_DAYS * 24 * 60 * 60 * 1000;
    const checkpointMs = Date.parse(lastCheckpointIso);
    const effectiveMs = Number.isFinite(checkpointMs)
      ? Math.max(maxCatchupFloorMs, Math.min(twentyFourHoursAgoMs, checkpointMs))
      : twentyFourHoursAgoMs;
    return {
      sinceIso: toIsoSeconds(new Date(effectiveMs)),
      modeDescription: `24h incremental (last checkpoint \`${lastCheckpointIso}\`)`,
    };
  }
  return {
    sinceIso: INITIAL_FORK_SINCE,
    modeDescription: `initial baseline scan since Saint fork & rename (after v1.0.9 / #2006)`,
  };
}

async function fetchUpstreamItems(
  sinceIso: string,
  seenPrNumbers: ReadonlySet<number>,
  seenCommitShas: ReadonlySet<string>,
): Promise<UpstreamItem[]> {
  const repoInfo = await ghFetchJson<GitHubRepoInfo>(
    `https://api.github.com/repos/${UPSTREAM_REPO}`,
  );
  const defaultBranch = repoInfo.default_branch ?? "main";

  // 1. Fetch merged pull requests via Search API (paginated).
  const searchQuery = `repo:${UPSTREAM_REPO} is:pr is:merged merged:>=${sinceIso}`;
  const allSearchItems: GitHubSearchIssueItem[] = [];
  for (let page = 1; page <= MAX_SEARCH_PAGES; page += 1) {
    const searchResult = await ghFetchJson<{ readonly items: GitHubSearchIssueItem[] }>(
      `https://api.github.com/search/issues?q=${encodeURIComponent(searchQuery)}&sort=updated&order=desc&per_page=100&page=${page}`,
    );
    allSearchItems.push(...searchResult.items);
    if (searchResult.items.length < 100) break;
  }

  const items: UpstreamItem[] = [];
  const mergedPrNumbersThisWindow = new Set<number>();

  const candidatePrs = allSearchItems.filter((pr) => {
    mergedPrNumbersThisWindow.add(pr.number);
    if (seenPrNumbers.has(pr.number)) return false;
    const author = pr.user?.login ?? "unknown";
    const labels = pr.labels.map((l) => l.name ?? "").filter(Boolean);
    return !isNoiseItem(pr.title, author, labels);
  });

  for (let i = 0; i < candidatePrs.length; i += 1) {
    const pr = candidatePrs[i]!;
    const author = pr.user?.login ?? "unknown";
    const labels = pr.labels.map((l) => l.name ?? "").filter(Boolean);
    let files: string[] = [];
    if (i < MAX_PR_FILE_LOOKUPS) {
      try {
        const prFiles = await ghFetchJson<GitHubPullFile[]>(
          `https://api.github.com/repos/${UPSTREAM_REPO}/pulls/${pr.number}/files?per_page=30`,
        );
        files = prFiles.map((f) => f.filename);
      } catch {
        // Non-fatal: proceed with title/body classification if file listing fails.
      }
    }
    const { category, priority } = classifyItem({
      title: pr.title,
      body: pr.body,
      files,
      labels,
    });
    items.push({
      kind: "pr",
      id: `pr-${pr.number}`,
      prNumber: pr.number,
      sha: null,
      title: sanitizeUntrustedText(pr.title),
      url: pr.html_url,
      author,
      timestamp: pr.pull_request?.merged_at ?? pr.closed_at ?? pr.updated_at,
      summary: extractShortSummary(pr.body),
      files: files.slice(0, 8),
      labels,
      category,
      priority,
      saintAreas: mapSaintAreas(files, pr.title),
    });
  }

  // 2. Fetch direct commits on default branch (paginated).
  const allCommits: GitHubCommitItem[] = [];
  for (let page = 1; page <= MAX_COMMIT_PAGES; page += 1) {
    const pageCommits = await ghFetchJson<GitHubCommitItem[]>(
      `https://api.github.com/repos/${UPSTREAM_REPO}/commits?sha=${encodeURIComponent(defaultBranch)}&since=${encodeURIComponent(sinceIso)}&per_page=100&page=${page}`,
    );
    allCommits.push(...pageCommits);
    if (pageCommits.length < 100) break;
  }

  for (const commit of allCommits) {
    const shortSha = commit.sha.slice(0, 7);
    if (seenCommitShas.has(shortSha)) continue;
    const rawMessage = commit.commit.message ?? "";
    const firstLine = rawMessage.split("\n", 1)[0]?.trim() ?? "";
    if (!firstLine) continue;

    // Skip commits that correspond to a merged PR we already captured or previously logged.
    const prRefMatch =
      firstLine.match(/\(#(\d+)\)\s*$/) ?? firstLine.match(/^Merge pull request #(\d+)\b/i);
    if (prRefMatch) {
      const refNum = Number.parseInt(prRefMatch[1]!, 10);
      if (mergedPrNumbersThisWindow.has(refNum) || seenPrNumbers.has(refNum)) {
        continue;
      }
    }

    const author = commit.author?.login ?? commit.commit.author?.name ?? "unknown";
    if (isNoiseItem(firstLine, author, [])) continue;

    const restBody = rawMessage.slice(firstLine.length).trim() || null;
    const { category, priority } = classifyItem({
      title: firstLine,
      body: restBody,
      files: [],
      labels: [],
    });
    items.push({
      kind: "commit",
      id: `commit-${shortSha}`,
      prNumber: null,
      sha: shortSha,
      title: sanitizeUntrustedText(firstLine),
      url: commit.html_url,
      author,
      timestamp: commit.commit.author?.date ?? new Date().toISOString(),
      summary: extractShortSummary(restBody),
      files: [],
      labels: [],
      category,
      priority,
      saintAreas: mapSaintAreas([], firstLine),
    });
  }

  const filtered = CORE_AND_SECURITY_ONLY
    ? items.filter((item) => item.category === "security" || item.category === "core")
    : items;

  const priorityRank: Record<Priority, number> = { high: 0, medium: 1, low: 2 };
  filtered.sort((a, b) => {
    const pDiff = priorityRank[a.priority] - priorityRank[b.priority];
    if (pDiff !== 0) return pDiff;
    return b.timestamp.localeCompare(a.timestamp);
  });

  return filtered;
}

function priorityBadge(priority: Priority): string {
  switch (priority) {
    case "high":
      return "🔴 High";
    case "medium":
      return "🟡 Medium";
    case "low":
      return "🟢 Low";
  }
}

function formatIssueMarkdown(input: {
  readonly items: ReadonlyArray<UpstreamItem>;
  readonly sinceIso: string;
  readonly checkedAtIso: string;
  readonly modeDescription: string;
  readonly todayDateStr: string;
  readonly isFollowUpComment: boolean;
}): string {
  const { items, sinceIso, checkedAtIso, modeDescription, todayDateStr, isFollowUpComment } = input;
  const prCount = items.filter((i) => i.kind === "pr").length;
  const commitCount = items.filter((i) => i.kind === "commit").length;
  const highCount = items.filter((i) => i.priority === "high").length;

  const lines: string[] = [];
  if (isFollowUpComment) {
    lines.push(`## 🔄 Additional upstream updates (${todayDateStr})`);
  } else {
    lines.push(
      `> Upstream scan of **[${UPSTREAM_REPO}](https://github.com/${UPSTREAM_REPO})** (since \`${sinceIso}\`, mode: ${modeDescription}).`,
      `> **Architecture note (Rust backend):** This repository's backend is **100% native Rust** (\`crates/saint-*\`; legacy \`apps/server\` TypeScript/Bun has been removed). When porting changes from upstream \`apps/server/*\`, inspect the intent/contract and convert the implementation to native Rust.`,
      `> Review items below and tick the ones worth porting or adapting to **Saint Hyper Agent**.`,
    );
  }

  lines.push(
    "",
    "| Metric | Count |",
    "| :--- | :---: |",
    `| Merged PRs | **${prCount}** |`,
    `| Direct Commits | **${commitCount}** |`,
    `| 🔴 High Priority (Core / Security) | **${highCount}** |`,
    "",
  );

  for (const cat of CATEGORIES) {
    const group = items.filter((item) => item.category === cat.id);
    if (group.length === 0) continue;
    lines.push(cat.heading, "");
    for (const item of group) {
      const refLabel =
        item.kind === "pr"
          ? `[${UPSTREAM_REPO}#${item.prNumber}](${item.url})`
          : `[\`${item.sha}\`](${item.url})`;
      const areas =
        item.saintAreas.length > 0
          ? ` · Saint: ${item.saintAreas.map((a) => `\`${a}\``).join(", ")}`
          : "";
      lines.push(
        `- [ ] **${priorityBadge(item.priority)}** — ${item.title} (${refLabel} by \`@${item.author}\`${areas})`,
      );
      if (item.summary) {
        lines.push(`  - *Summary*: ${item.summary}`);
      }
      if (item.files.length > 0) {
        lines.push(`  - *Files*: ${item.files.map((f) => `\`${f}\``).join(", ")}`);
      }
    }
    lines.push("");
  }

  const footer = `\n---\n_Generated automatically by \`.github/workflows/upstream-sync.yml\`._\n${buildCheckpointMarker(checkedAtIso)}\n`;
  const bodyContent = lines.join("\n").trim();
  const maxContentLen = MAX_BODY_CHARS - footer.length - 80;
  if (bodyContent.length <= maxContentLen) {
    return `${bodyContent}${footer}`;
  }
  return `${bodyContent.slice(0, maxContentLen)}\n\n_(Truncated due to GitHub issue size limit.)_${footer}`;
}

async function ensureUpstreamLabel(): Promise<void> {
  const response = await fetch(
    `https://api.github.com/repos/${TARGET_REPO}/labels/${encodeURIComponent(LABEL_NAME)}`,
    { headers: githubHeaders() },
  );
  if (response.ok) return;
  if (response.status !== 404) return;

  await fetch(`https://api.github.com/repos/${TARGET_REPO}/labels`, {
    method: "POST",
    headers: {
      ...githubHeaders(),
      "Content-Type": "application/json",
    },
    body: JSON.stringify({
      name: LABEL_NAME,
      color: "0e8a16",
      description: `Daily upstream core & security updates scanned from ${UPSTREAM_REPO}`,
    }),
  }).catch(() => {});
}

function writeStepSummary(markdown: string): void {
  const summaryPath = process.env.GITHUB_STEP_SUMMARY;
  if (!summaryPath) return;
  try {
    appendFileSync(summaryPath, `${markdown}\n`, "utf8");
  } catch {
    // Ignore step summary write failures outside GitHub Actions.
  }
}

async function main(): Promise<void> {
  const now = new Date();
  const checkedAtIso = toIsoSeconds(now);

  const { seenPrNumbers, seenCommitShas, existingTodayIssue, lastCheckpointIso, todayDateStr } =
    await fetchPreviouslySeen();
  const { sinceIso, modeDescription } = resolveScanWindow({ now, lastCheckpointIso });
  const items = await fetchUpstreamItems(sinceIso, seenPrNumbers, seenCommitShas);

  console.log(
    `Scanned ${UPSTREAM_REPO} since ${sinceIso} (${modeDescription}): found ${items.length} new relevant item(s).`,
  );

  if (items.length === 0) {
    writeStepSummary(
      `### Upstream Sync (${UPSTREAM_REPO} — ${todayDateStr})\n\nNo new relevant merged PRs or core commits found since \`${sinceIso}\` (${modeDescription}). No issue created.`,
    );
    return;
  }

  const prCount = items.filter((i) => i.kind === "pr").length;
  const commitCount = items.filter((i) => i.kind === "commit").length;
  const title = `[Upstream Sync] ${UPSTREAM_REPO} — ${todayDateStr} (${prCount} PRs, ${commitCount} commits)`;
  const body = formatIssueMarkdown({
    items,
    sinceIso,
    checkedAtIso,
    modeDescription,
    todayDateStr,
    isFollowUpComment: existingTodayIssue !== null,
  });

  if (DRY_RUN) {
    console.log(
      `\n=== DRY RUN TITLE ===\n${title}\n\n=== DRY RUN BODY ===\n${body.slice(0, 4000)}`,
    );
    writeStepSummary(`### DRY RUN — ${title}\n\n${body}`);
    return;
  }

  if (!GITHUB_TOKEN) {
    throw new Error("GITHUB_TOKEN is required to create or update GitHub issues.");
  }

  await ensureUpstreamLabel();

  if (existingTodayIssue) {
    const comment = await ghFetchJson<{ readonly html_url: string }>(
      `https://api.github.com/repos/${TARGET_REPO}/issues/${existingTodayIssue.number}/comments`,
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ body }),
      },
    );
    console.log(
      `Appended comment to today's issue #${existingTodayIssue.number}: ${comment.html_url}`,
    );
    writeStepSummary(
      `Appended ${items.length} new upstream item(s) to [#${existingTodayIssue.number}](${comment.html_url}).`,
    );
    return;
  }

  const created = await ghFetchJson<{ readonly number: number; readonly html_url: string }>(
    `https://api.github.com/repos/${TARGET_REPO}/issues`,
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        title,
        body,
        labels: [LABEL_NAME],
      }),
    },
  );
  console.log(`Created issue #${created.number}: ${created.html_url}`);
  writeStepSummary(
    `Created daily upstream digest issue [#${created.number}](${created.html_url}).`,
  );
}

await main();
