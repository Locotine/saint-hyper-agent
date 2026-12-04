// FILE: commandOutput.ts
// Purpose: Recognize the plain-text replies provider slash commands return (`/context`,
//          `/mcp`, `/model`, `/config`, "isn't available" notices, Antigravity print-mode
//          tables) so the transcript can render them as cards, and format any other
//          command output so its line breaks, `•` bullets and tab-separated rows survive.
// Layer: Pure web logic (no React)
// Notes: Every recognizer is tolerant and returns null on anything unexpected; callers fall
//        back to the line-preserving plain rendering, so no content is ever dropped.

import { parseClaudeUsageReport, type ClaudeUsageReport } from "./claudeUsageReport";

// ── /context ──────────────────────────────────────────────────────────────

export interface CommandOutputTable {
  readonly title: string;
  readonly headers: ReadonlyArray<string>;
  readonly rows: ReadonlyArray<ReadonlyArray<string>>;
}

export interface ContextCategory {
  readonly name: string;
  readonly tokens: number | null;
  readonly tokensLabel: string;
}

export interface ContextReport {
  readonly model: string | null;
  readonly usedTokens: number | null;
  readonly maxTokens: number | null;
  readonly usedLabel: string | null;
  readonly maxLabel: string | null;
  readonly usedPercent: number | null;
  /** Categories that hold context (free space and the autocompact buffer excluded). */
  readonly categories: ReadonlyArray<ContextCategory>;
  readonly autocompactBuffer: ContextCategory | null;
  readonly freeSpace: ContextCategory | null;
  /** Every other table (Custom Agents, Skills, MCP tools, …) for the details section. */
  readonly details: ReadonlyArray<CommandOutputTable>;
}

/** "13.1k" → 13100, "1m" → 1_000_000, "~230" → 230, "< 20" → 20; null when unreadable. */
export function parseTokenCount(value: string): number | null {
  const match = /^[~<>≈\s]*([\d,]+(?:\.\d+)?)\s*([kKmM])?$/.exec(value.trim());
  if (!match) return null;
  const base = Number(match[1]!.replace(/,/g, ""));
  if (!Number.isFinite(base)) return null;
  const unit = match[2]?.toLowerCase();
  return Math.round(base * (unit === "k" ? 1_000 : unit === "m" ? 1_000_000 : 1));
}

function splitTableRow(line: string): string[] {
  return line
    .trim()
    .replace(/^\|/, "")
    .replace(/\|$/, "")
    .split("|")
    .map((cell) => cell.trim());
}

function parseMarkdownTables(lines: ReadonlyArray<string>): CommandOutputTable[] {
  const tables: CommandOutputTable[] = [];
  let title = "";
  for (let index = 0; index < lines.length; index += 1) {
    const line = lines[index]!.trim();
    const heading = /^#{2,6}\s+(.+)$/.exec(line);
    if (heading) {
      title = heading[1]!.trim();
      continue;
    }
    const separator = lines[index + 1]?.trim() ?? "";
    if (!line.startsWith("|") || !/^\|?\s*:?-{2,}/.test(separator)) continue;
    const headers = splitTableRow(line);
    const rows: string[][] = [];
    index += 2;
    while (index < lines.length && lines[index]!.trim().startsWith("|")) {
      rows.push(splitTableRow(lines[index]!));
      index += 1;
    }
    index -= 1;
    tables.push({ title, headers, rows });
  }
  return tables;
}

export function parseContextReport(text: string): ContextReport | null {
  if (!/^\s*#{1,3}\s*Context Usage\s*$/m.test(text)) return null;
  const lines = text.replace(/\r\n?/g, "\n").split("\n");
  const model = /\*\*Model:\*\*\s*(.+?)\s*$/m.exec(text)?.[1]?.trim() ?? null;
  const tokens =
    /\*\*Tokens:\*\*\s*([~\d.,]+\s*[kKmM]?)\s*\/\s*([\d.,]+\s*[kKmM]?)(?:\s*\((\d+(?:\.\d+)?)%\))?/.exec(
      text,
    );
  const tables = parseMarkdownTables(lines);
  const categoryTable = tables.find((table) => /categor/i.test(table.title));
  const toCategory = (row: ReadonlyArray<string>): ContextCategory => ({
    name: row[0] ?? "",
    tokensLabel: row[1] ?? "",
    tokens: parseTokenCount(row[1] ?? ""),
  });
  const allCategories = (categoryTable?.rows ?? []).filter((row) => row[0]).map(toCategory);
  const usedTokens = tokens ? parseTokenCount(tokens[1]!) : null;
  if (usedTokens === null && allCategories.length === 0) return null;
  const maxTokens = tokens ? parseTokenCount(tokens[2]!) : null;
  const explicitPercent = tokens?.[3] !== undefined ? Number(tokens[3]) : null;
  return {
    model,
    usedTokens,
    maxTokens,
    usedLabel: tokens?.[1]?.trim() ?? null,
    maxLabel: tokens?.[2]?.trim() ?? null,
    usedPercent:
      explicitPercent ??
      (usedTokens !== null && maxTokens ? Math.min(100, (usedTokens / maxTokens) * 100) : null),
    categories: allCategories.filter(
      (category) => !/^(free space|autocompact buffer)$/i.test(category.name),
    ),
    autocompactBuffer:
      allCategories.find((category) => /^autocompact buffer$/i.test(category.name)) ?? null,
    freeSpace: allCategories.find((category) => /^free space$/i.test(category.name)) ?? null,
    details: tables.filter((table) => table !== categoryTable && table.rows.length > 0),
  };
}

// ── /mcp (Claude's one-line summary) ─────────────────────────────────────

export interface McpSummary {
  readonly total: number;
  readonly counts: ReadonlyArray<{ readonly label: string; readonly count: number }>;
}

export function parseMcpSummary(text: string): McpSummary | null {
  const match = /^\s*(\d+) MCP server\(s\):\s*([^.]*)\./.exec(text.trim());
  if (!match) return null;
  const counts = [...match[2]!.matchAll(/(\d+)\s+([a-z][a-z ]*?)\s*(?:,|$)/gi)].map((part) => ({
    count: Number(part[1]),
    label: part[2]!.trim(),
  }));
  return { total: Number(match[1]), counts };
}

// ── /model ────────────────────────────────────────────────────────────────

export interface ModelReport {
  readonly current: string;
  readonly isDefault: boolean;
  readonly available: ReadonlyArray<string>;
}

export function parseModelReport(text: string): ModelReport | null {
  const current = /^\s*Current model:\s*`?([^`\n]+?)`?\s*$/m.exec(text)?.[1]?.trim();
  if (!current) return null;
  const availableText = /Available:\s*(.+?)\s*$/m.exec(text)?.[1] ?? "";
  const available = availableText
    .replace(/\.$/, "")
    .split(/,\s*/)
    .map((entry) => entry.replace(/^or\s+/i, "").trim())
    .filter((entry) => entry.length > 0 && !/\s/.test(entry));
  const isDefault = /\(default\)\s*$/i.test(current);
  return {
    current: current.replace(/\s*\(default\)\s*$/i, ""),
    isDefault,
    available,
  };
}

// ── /config ───────────────────────────────────────────────────────────────

export interface ConfigRow {
  readonly key: string;
  readonly value: string;
}

export interface ConfigReport {
  /** "options" lists allowed values (Claude); "values" lists current values (Antigravity). */
  readonly kind: "options" | "values";
  readonly usage: string | null;
  readonly rows: ReadonlyArray<ConfigRow>;
}

const CONFIG_KEY = /^[A-Za-z][\w.-]*$/;

export function parseConfigReport(text: string): ConfigReport | null {
  const lines = text
    .replace(/\r\n?/g, "\n")
    .split("\n")
    .filter((line) => line.trim().length > 0);
  if (lines.length === 0) return null;
  // Claude: "Usage: /config key=value …" then "  key=a|b" per setting.
  if (/^Usage:\s*\/config\b/.test(lines[0]!.trim())) {
    const rows = lines.slice(1).map((line) => /^\s*([A-Za-z][\w.-]*)=(.*)$/.exec(line));
    if (rows.length === 0 || rows.some((row) => row === null)) return null;
    return {
      kind: "options",
      usage: lines[0]!.trim(),
      rows: rows.map((row) => ({ key: row![1]!, value: row![2]!.split("|").join(" | ") })),
    };
  }
  // Antigravity print mode: "key<TAB>value" per setting.
  if (lines.length < 3) return null;
  const rows = lines.map((line) => line.split("\t"));
  if (rows.some((cells) => cells.length !== 2 || !CONFIG_KEY.test(cells[0]!.trim()))) return null;
  return {
    kind: "values",
    usage: null,
    rows: rows.map((cells) => ({ key: cells[0]!.trim(), value: cells[1]!.trim() })),
  };
}

// ── "isn't available in this environment" ────────────────────────────────

export function parseUnavailableCommand(text: string): string | null {
  return /^\s*\/([\w:-]+) isn['’]t available in this environment\.?\s*$/.exec(text)?.[1] ?? null;
}

// ── Antigravity print-mode `/usage` / `/quota` table ─────────────────────

export interface QuotaTableRow {
  readonly group: string;
  readonly name: string;
  readonly remainingPercent: number;
  readonly resetsAt: string | null;
}

export function parseQuotaTable(text: string): ReadonlyArray<QuotaTableRow> | null {
  const lines = text
    .replace(/\r\n?/g, "\n")
    .split("\n")
    .filter((line) => line.trim().length > 0);
  if (lines.length === 0) return null;
  const rows: QuotaTableRow[] = [];
  for (const line of lines) {
    const cells = line.split("\t").map((cell) => cell.trim());
    const percent = /^(\d{1,3}(?:\.\d+)?)%$/.exec(cells[2] ?? "");
    if (cells.length < 3 || cells.length > 4 || !percent || !cells[0] || !cells[1]) return null;
    const resetsAt = cells[3] && !Number.isNaN(Date.parse(cells[3])) ? cells[3] : null;
    rows.push({
      group: cells[0],
      name: cells[1],
      remainingPercent: Number(percent[1]),
      resetsAt,
    });
  }
  return rows;
}

// ── Dispatch ──────────────────────────────────────────────────────────────

export type CommandOutput =
  | { readonly kind: "usage"; readonly report: ClaudeUsageReport }
  | { readonly kind: "context"; readonly report: ContextReport }
  | { readonly kind: "mcpSummary"; readonly summary: McpSummary }
  | { readonly kind: "model"; readonly report: ModelReport }
  | { readonly kind: "config"; readonly report: ConfigReport }
  | { readonly kind: "unavailable"; readonly command: string }
  | { readonly kind: "quotaTable"; readonly rows: ReadonlyArray<QuotaTableRow> };

/** The card a settled assistant reply should render as, or null for ordinary text. */
export function classifyCommandOutput(text: string): CommandOutput | null {
  const unavailable = parseUnavailableCommand(text);
  if (unavailable) return { kind: "unavailable", command: unavailable };
  const mcp = parseMcpSummary(text);
  if (mcp) return { kind: "mcpSummary", summary: mcp };
  const model = parseModelReport(text);
  if (model) return { kind: "model", report: model };
  const context = parseContextReport(text);
  if (context) return { kind: "context", report: context };
  const usage = parseClaudeUsageReport(text);
  if (usage) return { kind: "usage", report: usage };
  const quota = parseQuotaTable(text);
  if (quota) return { kind: "quotaTable", rows: quota };
  const config = parseConfigReport(text);
  if (config) return { kind: "config", report: config };
  return null;
}

// ── Plain command output → markdown that keeps its shape ─────────────────

const BULLET_LINE = /^\s*[•·▪◦‣]\s+(.*)$/;

function escapeTableCell(value: string): string {
  return value.replace(/\|/g, "\\|");
}

/**
 * Rewrites plain command output as markdown that renders the way it reads: `•` lines become
 * a list, runs of tab-separated lines become a table, and (with remark-breaks) every other
 * single newline stays a line break. Returns the text unchanged when nothing applies.
 */
export function formatPlainCommandOutput(text: string): string {
  const lines = text.replace(/\r\n?/g, "\n").split("\n");
  const output: string[] = [];
  let index = 0;
  while (index < lines.length) {
    const line = lines[index]!;
    if (line.includes("\t")) {
      const run: string[][] = [];
      while (index < lines.length && lines[index]!.includes("\t")) {
        run.push(lines[index]!.split("\t").map((cell) => escapeTableCell(cell.trim())));
        index += 1;
      }
      if (run.length >= 2) {
        const width = Math.max(...run.map((cells) => cells.length));
        const pad = (cells: string[]) => [
          ...cells,
          ...Array.from({ length: width - cells.length }, () => ""),
        ];
        if (output.length > 0 && output.at(-1) !== "") output.push("");
        // GFM needs a header row; command tables have none, so it stays empty.
        output.push(`| ${pad([]).join(" | ")} |`);
        output.push(`| ${Array.from({ length: width }, () => "---").join(" | ")} |`);
        for (const cells of run) output.push(`| ${pad(cells).join(" | ")} |`);
        output.push("");
        continue;
      }
      output.push(run[0]!.join("  "));
      continue;
    }
    const bullet = BULLET_LINE.exec(line);
    if (bullet) {
      if (output.length > 0 && output.at(-1) !== "" && !output.at(-1)!.startsWith("- ")) {
        output.push("");
      }
      output.push(`- ${bullet[1]!.replace(/\s{2,}/g, " ")}`);
      index += 1;
      if (!BULLET_LINE.test(lines[index] ?? "")) output.push("");
      continue;
    }
    output.push(line);
    index += 1;
  }
  return output
    .join("\n")
    .replace(/\n{3,}/g, "\n\n")
    .trimEnd();
}

/**
 * Antigravity's print-mode quota rows as rate-limit rows named the way Saint's live
 * Antigravity snapshot names them: the Gemini pool keeps plain `5h` / `Weekly`, other
 * groups get a prefix (`Claude 5h`), so the same window pickers apply.
 */
export function quotaTableToRateRows(
  rows: ReadonlyArray<QuotaTableRow>,
): Array<{ id: string; label: string; remainingPercent: number; resetsAt?: string }> {
  return rows.map((row, index) => {
    const window = /five|5\s*h/i.test(row.name) ? "5h" : /week/i.test(row.name) ? "Weekly" : null;
    const groupPrefix = /^gemini\b/i.test(row.group)
      ? ""
      : `${row.group.replace(/\s*models?$/i, "")} `;
    const label = window ? `${groupPrefix}${window}` : `${row.group} · ${row.name}`;
    return {
      id: `quota-${index}`,
      label,
      remainingPercent: row.remainingPercent,
      ...(row.resetsAt ? { resetsAt: row.resetsAt } : {}),
    };
  });
}
