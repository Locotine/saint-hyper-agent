// FILE: claudeUsageReport.ts
// Purpose: Parse the plain-text report Claude Code's `/usage` slash command returns, so the
//          transcript can show it as a card instead of one collapsed markdown paragraph.
// Layer: Pure web logic (no React)
// Notes: The raw layout is not a stable contract. Lines may be newline-separated or arrive
//        collapsed into paragraphs, so the text is first re-split on the report's known
//        markers. Text that does not look like a /usage report returns null and keeps the
//        plain rendering; unrecognized lines inside a report are kept in `extraLines`.

export type ClaudeUsageLimitKind = "session" | "weekAll" | "other";

export interface ClaudeUsageLimit {
  /** Label as printed, e.g. "Current week (all models)". */
  readonly label: string;
  /** Short label for compact display, e.g. "Weekly", "5h", "Fable". */
  readonly shortLabel: string;
  readonly kind: ClaudeUsageLimitKind;
  readonly usedPercent: number | null;
  /** Reset text without the timezone, e.g. "Dec 9, 4:59am". */
  readonly resetText: string | null;
}

export interface ClaudeUsageTip {
  readonly percent: number;
  readonly text: string;
}

export interface ClaudeUsageChip {
  readonly name: string;
  readonly percent: number | null;
}

export interface ClaudeUsageTopList {
  readonly items: ReadonlyArray<ClaudeUsageChip>;
  /** Count from a trailing "+N more", when present. */
  readonly moreCount: number | null;
}

export interface ClaudeUsageWindow {
  /** e.g. "Last 24h". */
  readonly label: string;
  readonly requests: number | null;
  readonly sessions: number | null;
  readonly tips: ReadonlyArray<ClaudeUsageTip>;
  readonly topSkills: ClaudeUsageTopList | null;
  readonly topSubagents: ClaudeUsageTopList | null;
  readonly topMcpServers: ClaudeUsageTopList | null;
}

export interface ClaudeUsageReport {
  /** Lines before the first limit, e.g. "You are currently using your subscription…". */
  readonly headerLines: ReadonlyArray<string>;
  /** "Subscription" when the header names the billing source, else null. */
  readonly planLabel: string | null;
  readonly timezone: string | null;
  readonly limits: ReadonlyArray<ClaudeUsageLimit>;
  /** The "What's contributing to your usage?" heading, when present. */
  readonly contributionsTitle: string | null;
  /** The qualifier after it, e.g. "Approximate · sessions on this machine only · shares overlap". */
  readonly contributionsNote: string | null;
  readonly windows: ReadonlyArray<ClaudeUsageWindow>;
  /** Lines the parser did not recognize, kept so no content is lost. */
  readonly extraLines: ReadonlyArray<string>;
}

// Markers that always start a new logical line. Inserting "\n" before them is harmless when
// the text is already newline-separated (empty lines are dropped later).
const LINE_START_MARKERS: ReadonlyArray<RegExp> = [
  /\s*(?=Current (?:week|session)\b)/g,
  /\s*(?=What['’]s contributing\b)/g,
  /\s*(?=Last \d+\s*(?:h|d|w|hours?|days?|weeks?)\s*·)/g,
  /\s*(?=Top (?:skills|subagents|MCP servers):)/g,
  /\s*(?=Resets?\b(?! in\b)[^\n·]*\d)/g,
];
// A tip starts with "NN% " followed by a word ("69% Start fresh…", "95% of your usage…");
// "NN% used" belongs to a limit.
const TIP_START = /(?<=\S)\s+(?=\d{1,3}% (?!used\b)[A-Za-z])/g;

const LIMIT_HEADER = /^(Current (?:week|session)\b(?:\s*\([^)]*\))?)\s*:?\s*(.*)$/;
const USED_PERCENT = /(\d{1,3}(?:\.\d+)?)%\s*used\b/i;
const RESET_TEXT = /\bresets?\s+(.+)$/i;
// "What's contributing to your usage?" and the newer "…to your limits usage?".
const CONTRIBUTIONS = /^(What['’]s contributing to your (?:[a-z]+ )?usage\??)\s*(.*)$/;
const WINDOW_HEADER = /^(Last \d+\s*(?:h|d|w|hours?|days?|weeks?))\s*(?:·\s*(.*))?$/;
const TIP_LINE = /^(\d{1,3})%\s+(.+)$/;
const TOP_LINE = /^Top (skills|subagents|MCP servers):\s*(.*)$/;
const MORE_ITEM = /^\+\s*(\d+)\s+more$/i;
const CHIP_ITEM = /^(.*?)\s+(\d{1,3}(?:\.\d+)?)%$/;
const TIMEZONE_SUFFIX = /\s*\(([A-Za-z_]+\/[A-Za-z_/+-]+|UTC|GMT[+-]?\d*)\)\s*$/;
const PLAN_LINE = /\busing your (.+?) to power\b/i;
const BAR_GLYPHS = /[█▉▊▋▌▍▎▏░▒▓■□]+/g;

function splitIntoLogicalLines(text: string): string[] {
  let normalized = text.replace(/\r\n?/g, "\n");
  for (const marker of LINE_START_MARKERS) {
    normalized = normalized.replace(marker, (match, offset: number) =>
      offset === 0 ? match.trimStart() : "\n",
    );
  }
  normalized = normalized.replace(TIP_START, "\n");
  return normalized
    .split("\n")
    .map((line) => line.replace(BAR_GLYPHS, " ").replace(/\s+/g, " ").trim())
    .filter((line) => line.length > 0);
}

function parseCount(value: string | undefined): number | null {
  if (!value) return null;
  const parsed = Number(value.replace(/,/g, ""));
  return Number.isFinite(parsed) ? parsed : null;
}

function splitResetText(value: string): { resetText: string; timezone: string | null } {
  const zone = TIMEZONE_SUFFIX.exec(value);
  if (!zone) return { resetText: value.trim(), timezone: null };
  return { resetText: value.slice(0, zone.index).trim(), timezone: zone[1] ?? null };
}

function classifyLimit(label: string): { kind: ClaudeUsageLimitKind; shortLabel: string } {
  if (/^Current session\b/i.test(label)) return { kind: "session", shortLabel: "5h" };
  const qualifier = /\(([^)]+)\)/.exec(label)?.[1]?.trim();
  if (!qualifier || /^all models$/i.test(qualifier)) {
    return { kind: "weekAll", shortLabel: "Weekly" };
  }
  return { kind: "other", shortLabel: qualifier.replace(/\s+only$/i, "") };
}

function parseTopList(value: string): ClaudeUsageTopList {
  const items: ClaudeUsageChip[] = [];
  let moreCount: number | null = null;
  for (const rawItem of value.split(",")) {
    const item = rawItem.trim();
    if (item.length === 0 || /^(?:\.{3}|…)$/.test(item)) continue;
    const more = MORE_ITEM.exec(item);
    if (more) {
      moreCount = parseCount(more[1]);
      continue;
    }
    const chip = CHIP_ITEM.exec(item);
    items.push(
      chip ? { name: chip[1]!.trim(), percent: Number(chip[2]) } : { name: item, percent: null },
    );
  }
  return { items, moreCount };
}

interface MutableLimit {
  label: string;
  shortLabel: string;
  kind: ClaudeUsageLimitKind;
  usedPercent: number | null;
  resetText: string | null;
}

interface MutableWindow {
  label: string;
  requests: number | null;
  sessions: number | null;
  tips: ClaudeUsageTip[];
  topSkills: ClaudeUsageTopList | null;
  topSubagents: ClaudeUsageTopList | null;
  topMcpServers: ClaudeUsageTopList | null;
}

/**
 * Parses a `/usage` report. Returns null unless the text carries the report's signature: at
 * least one "Current week/session … NN% used" limit, or the "What's contributing to your
 * usage?" section with at least one "Last N(h|d) ·" window. Prose that merely mentions
 * usage also returns null when unrecognized lines outnumber recognized ones.
 */
export function parseClaudeUsageReport(text: string): ClaudeUsageReport | null {
  if (!/Current (?:week|session)\b|What['’]s contributing to your (?:[a-z]+ )?usage/.test(text)) {
    return null;
  }
  // Authored markdown (fences, headings, tables, lists) is an assistant answer, not the report.
  if (/^\s*(?:```|#{1,6}\s|\|.*\||[-*+]\s|\d+\.\s)/m.test(text)) return null;

  const lines = splitIntoLogicalLines(text);
  const headerLines: string[] = [];
  const limits: MutableLimit[] = [];
  const windows: MutableWindow[] = [];
  const extraLines: string[] = [];
  let timezone: string | null = null;
  let contributionsTitle: string | null = null;
  let contributionsNote: string | null = null;
  let recognized = 0;
  let currentLimit: MutableLimit | null = null;
  let currentWindow: MutableWindow | null = null;
  let seenStructure = false;

  const applyReset = (limit: MutableLimit, value: string) => {
    const split = splitResetText(value);
    limit.resetText = split.resetText.length > 0 ? split.resetText : null;
    timezone ??= split.timezone;
  };
  const applyLimitDetails = (limit: MutableLimit, value: string) => {
    const used = USED_PERCENT.exec(value);
    if (used) limit.usedPercent = Number(used[1]);
    const reset = RESET_TEXT.exec(value);
    if (reset?.[1]) applyReset(limit, reset[1]);
  };

  for (const line of lines) {
    const limitHeader = LIMIT_HEADER.exec(line);
    if (limitHeader) {
      seenStructure = true;
      recognized += 1;
      currentWindow = null;
      const label = limitHeader[1]!.trim();
      currentLimit = { label, ...classifyLimit(label), usedPercent: null, resetText: null };
      limits.push(currentLimit);
      if (limitHeader[2]) applyLimitDetails(currentLimit, limitHeader[2]);
      continue;
    }

    const contributions = CONTRIBUTIONS.exec(line);
    if (contributions) {
      seenStructure = true;
      recognized += 1;
      currentLimit = null;
      currentWindow = null;
      contributionsTitle = contributions[1]!.trim();
      const note = contributions[2]?.trim();
      contributionsNote = note && note.length > 0 ? note : null;
      continue;
    }

    const windowHeader = WINDOW_HEADER.exec(line);
    if (windowHeader) {
      seenStructure = true;
      recognized += 1;
      currentLimit = null;
      const meta = windowHeader[2] ?? "";
      currentWindow = {
        label: windowHeader[1]!.replace(/\s+/g, " ").trim(),
        requests: parseCount(/([\d,]+)\s+requests?/i.exec(meta)?.[1]),
        sessions: parseCount(/([\d,]+)\s+sessions?/i.exec(meta)?.[1]),
        tips: [],
        topSkills: null,
        topSubagents: null,
        topMcpServers: null,
      };
      windows.push(currentWindow);
      continue;
    }

    // Lines that belong to the limit just opened (bar + "NN% used" line, "Resets …" line).
    if (currentLimit && (USED_PERCENT.test(line) || /^resets?\b/i.test(line))) {
      recognized += 1;
      applyLimitDetails(currentLimit, line);
      continue;
    }

    if (currentWindow) {
      const top = TOP_LINE.exec(line);
      if (top) {
        recognized += 1;
        const list = parseTopList(top[2] ?? "");
        if (top[1] === "skills") currentWindow.topSkills = list;
        else if (top[1] === "subagents") currentWindow.topSubagents = list;
        else currentWindow.topMcpServers = list;
        continue;
      }
      const tip = TIP_LINE.exec(line);
      if (tip) {
        recognized += 1;
        currentWindow.tips.push({ percent: Number(tip[1]), text: tip[2]!.trim() });
        continue;
      }
    }

    // The qualifier may sit on its own line under the contributions heading.
    if (contributionsTitle !== null && contributionsNote === null && windows.length === 0) {
      recognized += 1;
      contributionsNote = line;
      continue;
    }

    if (!seenStructure) {
      headerLines.push(line);
      continue;
    }
    extraLines.push(line);
  }

  const hasLimit = limits.some((limit) => limit.usedPercent !== null);
  const hasContributions = contributionsTitle !== null && windows.length > 0;
  if (!hasLimit && !hasContributions) return null;
  if (extraLines.length + headerLines.length > recognized) return null;

  const planMatch = headerLines.map((line) => PLAN_LINE.exec(line)).find(Boolean);
  const planWord = planMatch?.[1]?.trim();

  return {
    headerLines,
    planLabel: planWord ? planWord.charAt(0).toUpperCase() + planWord.slice(1) : null,
    timezone,
    limits,
    contributionsTitle,
    contributionsNote,
    windows,
    extraLines,
  };
}
