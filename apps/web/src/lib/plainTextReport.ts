// FILE: plainTextReport.ts
// Purpose: Decide whether a settled assistant message is plain-text command output (slash
//          command reports, status dumps) whose single newlines must survive rendering.
// Layer: Pure web logic (no React)
// Notes: Markdown collapses single newlines inside a paragraph. Regular assistant prose is
//        authored markdown and keeps that behavior; only text with no markdown syntax that is
//        laid out as several short consecutive lines is treated as a line-oriented report.

const MIN_REPORT_LINES = 4;
const MIN_SINGLE_NEWLINE_JOINS = 2;
const MAX_REPORT_LINE_LENGTH = 160;

// Block syntax: fences, headings, lists, blockquotes, tables, rules, indented code.
const MARKDOWN_BLOCK_LINE =
  /^(?:\s*(?:```|~~~|#{1,6}\s|[-*+]\s|\d+[.)]\s|>|\|)|\s*(?:-{3,}|\*{3,}|_{3,})\s*$|(?: {4}|\t)\S)/;
// Inline syntax an author would only write in markdown: emphasis, links, images, HTML breaks.
const MARKDOWN_INLINE = /\*\*|__|\]\(|!\[|<br\s*\/?>/i;

/** True when any line uses markdown block or inline syntax (authored markdown, not output). */
export function hasMarkdownSyntax(text: string): boolean {
  return text
    .replace(/\r\n?/g, "\n")
    .split("\n")
    .some((line) => MARKDOWN_BLOCK_LINE.test(line) || MARKDOWN_INLINE.test(line));
}

/**
 * True when `text` reads as line-oriented plain output: at least four non-empty lines, at
 * least two of them directly following another line (a single newline markdown would join),
 * every line at most 160 characters, and no markdown block or inline syntax.
 */
export function isPlainTextLineReport(text: string): boolean {
  const lines = text.replace(/\r\n?/g, "\n").split("\n");
  let nonEmptyLines = 0;
  let singleNewlineJoins = 0;
  let previousNonEmpty = false;
  for (const line of lines) {
    const trimmed = line.trim();
    if (trimmed.length === 0) {
      previousNonEmpty = false;
      continue;
    }
    if (trimmed.length > MAX_REPORT_LINE_LENGTH) return false;
    if (MARKDOWN_BLOCK_LINE.test(line) || MARKDOWN_INLINE.test(line)) return false;
    nonEmptyLines += 1;
    if (previousNonEmpty) singleNewlineJoins += 1;
    previousNonEmpty = true;
  }
  return nonEmptyLines >= MIN_REPORT_LINES && singleNewlineJoins >= MIN_SINGLE_NEWLINE_JOINS;
}
