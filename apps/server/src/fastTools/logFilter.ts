// FILE: logFilter.ts
// Purpose: Deterministic test, typecheck, lint, and build output filter that strips ANSI
//          noise and passing walls, keeping structured failure summaries for fast agent turns.
// Layer: Fast Tools core

export type CheckLogRunnerKind =
  | "vitest"
  | "node-test"
  | "tsc"
  | "cargo"
  | "oxlint"
  | "bun"
  | "generic";

export interface FilterCheckLogInput {
  readonly command: string;
  readonly args?: readonly string[] | undefined;
  readonly stdout: string;
  readonly stderr: string;
  readonly exitCode: number | null;
  readonly timedOut?: boolean | undefined;
  readonly runner?: CheckLogRunnerKind | "auto" | undefined;
  readonly maxFailures?: number | undefined;
  readonly maxDetailLinesPerFailure?: number | undefined;
}

export interface FilteredLogFailure {
  readonly title: string;
  readonly location?: string | undefined;
  readonly detail: readonly string[];
}

export interface FilteredCheckLogResult {
  readonly ok: boolean;
  readonly exitCode: number | null;
  readonly timedOut: boolean;
  readonly runner: CheckLogRunnerKind;
  readonly summary: string;
  readonly rawChars: number;
  readonly filteredChars: number;
  readonly reductionPct: number;
  readonly totalFailures: number;
  readonly truncatedFailures: boolean;
  readonly failures: readonly FilteredLogFailure[];
  readonly tail?: readonly string[] | undefined;
}

const DEFAULT_MAX_FAILURES = 30;
const DEFAULT_MAX_DETAIL_LINES = 6;
const MAX_LINE_CHARS = 220;
const MAX_TAIL_LINES_FAIL = 12;
const MAX_TAIL_LINES_PASS = 6;

const ESC = String.fromCharCode(0x1b);
const BEL = String.fromCharCode(0x07);
const ANSI_ESCAPE_RE = new RegExp(
  `${ESC}(?:\\[[0-9;?]*[ -/]*[@-~]|\\][^${BEL}${ESC}]*(?:${BEL}|${ESC}\\\\)|[@-Z\\\\-_])`,
  "g",
);

export function stripAnsi(text: string): string {
  return text.replace(ANSI_ESCAPE_RE, "");
}

/** Retain the final frame of progress-bar `\r` overwrites on each line. */
export function simulateCarriageReturns(text: string): string {
  return text
    .split("\n")
    .map((rawLine) => {
      const withoutCr = rawLine.endsWith("\r") ? rawLine.slice(0, -1) : rawLine;
      if (!withoutCr.includes("\r")) return withoutCr;
      const segments = withoutCr.split("\r");
      for (let i = segments.length - 1; i >= 0; i -= 1) {
        if (segments[i]!.length > 0) return segments[i]!;
      }
      return "";
    })
    .join("\n");
}

/** Collapse consecutive identical lines into `<line> [repeated ×N]`. */
export function collapseRepeatedLines(text: string): string {
  const out: string[] = [];
  let prev: string | undefined;
  let count = 0;
  const flush = () => {
    if (prev === undefined) return;
    out.push(count > 1 ? `${prev} [repeated ×${count}]` : prev);
  };
  for (const line of text.split("\n")) {
    if (line === prev) {
      count += 1;
    } else {
      flush();
      prev = line;
      count = 1;
    }
  }
  flush();
  return out.join("\n");
}

function normalizeText(text: string): string {
  return collapseRepeatedLines(stripAnsi(simulateCarriageReturns(text)));
}

function clipLine(line: string, maxChars = MAX_LINE_CHARS): string {
  const trimmedEnd = line.trimEnd();
  if (trimmedEnd.length <= maxChars) return trimmedEnd;
  return `${trimmedEnd.slice(0, maxChars - 1)}…`;
}

function splitNonEmptyLines(text: string): string[] {
  return text
    .split("\n")
    .map((line) => line.trimEnd())
    .filter((line) => line.trim().length > 0);
}

const TSC_DIAG_PAREN_RE = /^(.+?)\((\d+),(\d+)\):\s+(error|warning)\s+(TS\d+):\s*(.+)$/;
const TSC_DIAG_COLON_RE = /^(.+?):(\d+):(\d+)\s+-\s+(error|warning)\s+(TS\d+):\s*(.+)$/;
const VITEST_SUMMARY_RE = /^\s*(Test Files|Tests|Errors|Start at|Duration)\s+\S/;
const VITEST_FAIL_HEADER_RE = /^\s*FAIL\s+(.+)$/;
const VITEST_FRAME_RE = /^\s*[❯>]\s+(.+?:\d+:\d+)/;
const VITEST_RULE_RE = /^[⎯─━═-]{8,}$/;
const CARGO_ERROR_RE = /^error(?:\[(E\d+)\])?:\s*(.+)$/;
const CARGO_LOCATION_RE = /^\s*-->\s+(.+)$/;
const CARGO_TEST_RESULT_RE = /^test result:\s+(ok|FAILED)\..+$/;
const CARGO_TEST_STDOUT_RE = /^----\s+(.+?)\s+stdout\s+----$/;
const CARGO_TEST_FAILED_LINE_RE = /^test\s+(.+?)\s+\.\.\.\s+FAILED$/;
const OXLINT_SUMMARY_RE = /Found\s+(\d+)\s+warnings?\s+and\s+(\d+)\s+errors?\./;
const OXLINT_ERROR_LINE_RE = /^\s*[×✖]\s+(.+)$/;
const OXLINT_LOC_RE = /[╭┌]─\[(.+?:\d+:\d+)\]/;

export function detectCheckLogRunner(
  command: string,
  args: readonly string[],
  combinedClean: string,
): CheckLogRunnerKind {
  // Prefer concrete output signatures first because package scripts (`bun run ...`, `npm run ...`)
  // wrap vitest, tsc/tsgo, oxlint, or cargo.
  if (
    /(?:^|\n)\s*Test Files\s+\d+/.test(combinedClean) ||
    /(?:^|\n)\s*FAIL\s+\S+.*\s>\s/.test(combinedClean) ||
    /(?:^|\n)\s*[✓√]\s+\S+.*\(\d+\s*tests?\)/.test(combinedClean)
  ) {
    return "vitest";
  }
  if (
    /(?:^|\n)[^\s(]+\(\d+,\d+\):\s+error\s+TS\d+:/.test(combinedClean) ||
    /(?:^|\n)[^\s:]+:\d+:\d+\s+-\s+error\s+TS\d+:/.test(combinedClean)
  ) {
    return "tsc";
  }
  if (
    OXLINT_SUMMARY_RE.test(combinedClean) ||
    /(?:^|\n)\s*[×✖]\s+.+\([\w/-]+\)\s*$/m.test(combinedClean)
  ) {
    return "oxlint";
  }
  if (
    /(?:^|\n)test result:\s+(?:ok|FAILED)\./.test(combinedClean) ||
    /(?:^|\n)error\[E\d+\]:/.test(combinedClean)
  ) {
    return "cargo";
  }
  if (
    /(?:^|\n)ℹ\s+tests\s+\d+/.test(combinedClean) ||
    /(?:^|\n)✖\s+failing tests:/.test(combinedClean)
  ) {
    return "node-test";
  }

  const cmd = command.trim().toLowerCase();
  const joinedArgs = args.join(" ").toLowerCase();
  if (cmd === "vitest" || joinedArgs.includes("vitest")) return "vitest";
  if (cmd === "node" && /\B--test\b/.test(joinedArgs)) return "node-test";
  if (cmd === "tsc" || cmd === "tsgo" || /\b(?:tsc|tsgo|typecheck)\b/.test(joinedArgs)) {
    return "tsc";
  }
  if (cmd === "cargo" || cmd === "rustc") return "cargo";
  if (cmd === "oxlint" || /\boxlint\b/.test(joinedArgs)) return "oxlint";
  if (cmd === "bun" || cmd === "bunx") return "bun";
  return "generic";
}

function filterVitest(
  clean: string,
  ok: boolean,
  maxFailures: number,
  maxDetailLines: number,
): {
  readonly summary: string;
  readonly failures: readonly FilteredLogFailure[];
  readonly totalFailures: number;
  readonly tail?: readonly string[] | undefined;
} {
  const lines = clean.split("\n");
  const summaryParts: string[] = [];
  for (const line of lines) {
    const trimmed = line.trim();
    if (/^(Test Files|Tests|Errors|Duration)\s+/.test(trimmed)) {
      summaryParts.push(trimmed.replace(/\s{2,}/g, " "));
    }
  }
  // Keep only the last block of summary metrics if multiple runs appeared.
  const latestSummary = summaryParts.slice(-4).join(" | ");

  if (ok) {
    return {
      summary: latestSummary || "vitest: passed",
      failures: [],
      totalFailures: 0,
    };
  }

  const allFailures: FilteredLogFailure[] = [];
  let i = 0;
  while (i < lines.length) {
    const line = lines[i]!;
    const headerMatch = VITEST_FAIL_HEADER_RE.exec(line);
    if (!headerMatch) {
      i += 1;
      continue;
    }
    const title = clipLine(headerMatch[1]!.trim());
    let location: string | undefined;
    const detail: string[] = [];
    i += 1;

    while (i < lines.length) {
      const next = lines[i]!;
      const trimmed = next.trim();
      if (VITEST_FAIL_HEADER_RE.test(next) || VITEST_SUMMARY_RE.test(next)) {
        break;
      }
      if (trimmed.length === 0 || VITEST_RULE_RE.test(trimmed)) {
        i += 1;
        continue;
      }
      if (trimmed.startsWith("stdout |") || trimmed.startsWith("stderr |")) {
        i += 1;
        continue;
      }
      const frameMatch = VITEST_FRAME_RE.exec(next);
      if (frameMatch) {
        const frameLoc = frameMatch[1]!.trim();
        if (!location && !frameLoc.includes("node_modules")) {
          location = frameLoc;
        }
        if (detail.length < maxDetailLines && !frameLoc.includes("node_modules")) {
          detail.push(clipLine(`at ${frameLoc}`));
        }
        i += 1;
        continue;
      }
      if (trimmed.startsWith("at ") && trimmed.includes("node_modules")) {
        i += 1;
        continue;
      }
      if (detail.length < maxDetailLines) {
        detail.push(clipLine(trimmed));
      }
      i += 1;
    }

    allFailures.push({
      title,
      ...(location ? { location } : {}),
      detail,
    });
  }

  // Fallback when Vitest failed before reporting FAIL blocks (e.g. startup/config error).
  if (allFailures.length === 0) {
    const generic = filterGeneric(clean, false, maxFailures, maxDetailLines);
    return {
      summary: latestSummary || generic.summary,
      failures: generic.failures,
      totalFailures: generic.totalFailures,
      tail: generic.tail,
    };
  }

  return {
    summary: latestSummary || `vitest: ${allFailures.length} failure(s)`,
    failures: allFailures.slice(0, maxFailures),
    totalFailures: allFailures.length,
  };
}

function filterTsc(
  clean: string,
  ok: boolean,
  maxFailures: number,
  maxDetailLines: number,
): {
  readonly summary: string;
  readonly failures: readonly FilteredLogFailure[];
  readonly totalFailures: number;
  readonly tail?: readonly string[] | undefined;
} {
  const lines = clean.split("\n");
  const allFailures: FilteredLogFailure[] = [];
  const files = new Set<string>();
  let warningCount = 0;

  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i]!;
    const match = TSC_DIAG_PAREN_RE.exec(line) ?? TSC_DIAG_COLON_RE.exec(line);
    if (!match) continue;
    const [, filePath, lineNo, colNo, severity, code, message] = match;
    if (severity === "warning") {
      warningCount += 1;
      continue;
    }
    files.add(filePath!);
    const detail: string[] = [];
    // Collect indented continuation lines (nested assignability explanations).
    let j = i + 1;
    while (j < lines.length && /^\s{2,}\S/.test(lines[j]!)) {
      if (detail.length < Math.min(maxDetailLines, 3)) {
        detail.push(clipLine(lines[j]!.trim()));
      }
      j += 1;
    }
    i = j - 1;
    allFailures.push({
      title: clipLine(`${code}: ${message!.trim()}`),
      location: `${filePath}:${lineNo}:${colNo}`,
      detail,
    });
  }

  if (ok && allFailures.length === 0) {
    return {
      summary: warningCount > 0 ? `tsc: 0 errors (${warningCount} warning(s))` : "tsc: 0 errors",
      failures: [],
      totalFailures: 0,
    };
  }

  if (allFailures.length === 0) {
    return filterGeneric(clean, ok, maxFailures, maxDetailLines);
  }

  const warningNote = warningCount > 0 ? `, ${warningCount} warning(s)` : "";
  return {
    summary: `tsc: ${allFailures.length} error(s) across ${files.size} file(s)${warningNote}`,
    failures: allFailures.slice(0, maxFailures),
    totalFailures: allFailures.length,
  };
}

function filterCargo(
  clean: string,
  ok: boolean,
  maxFailures: number,
  maxDetailLines: number,
): {
  readonly summary: string;
  readonly failures: readonly FilteredLogFailure[];
  readonly totalFailures: number;
  readonly tail?: readonly string[] | undefined;
} {
  const lines = clean.split("\n");
  const testResultLines: string[] = [];
  let warningCount = 0;
  for (const line of lines) {
    const trimmed = line.trim();
    if (CARGO_TEST_RESULT_RE.test(trimmed)) {
      testResultLines.push(trimmed);
    } else if (/^warning(?:\[[^\]]+\])?:/.test(trimmed)) {
      warningCount += 1;
    }
  }

  if (ok) {
    const summaryBase =
      testResultLines.length > 0 ? testResultLines.slice(-3).join(" | ") : "cargo: ok";
    return {
      summary: warningCount > 0 ? `${summaryBase} (${warningCount} warning(s))` : summaryBase,
      failures: [],
      totalFailures: 0,
    };
  }

  const allFailures: FilteredLogFailure[] = [];
  const seenFailedTests = new Set<string>();

  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i]!;

    // 1. Rust compiler error blocks
    const errMatch = CARGO_ERROR_RE.exec(line);
    if (errMatch) {
      const code = errMatch[1];
      const msg = errMatch[2]!.trim();
      if (
        !code &&
        (/^aborting due to /i.test(msg) ||
          /^could not compile /i.test(msg) ||
          /^test failed, to rerun/i.test(msg))
      ) {
        continue;
      }
      let location: string | undefined;
      const detail: string[] = [];
      let j = i + 1;
      while (j < lines.length) {
        const next = lines[j]!;
        if (next.trim().length === 0) break;
        if (CARGO_ERROR_RE.test(next) || /^warning(?:\[[^\]]+\])?:/.test(next)) break;
        const locMatch = CARGO_LOCATION_RE.exec(next);
        if (locMatch) {
          if (!location) location = locMatch[1]!.trim();
          j += 1;
          continue;
        }
        if (detail.length < maxDetailLines) {
          const trimmed = next.trim();
          if (trimmed !== "|") {
            detail.push(clipLine(trimmed));
          }
        }
        j += 1;
      }
      i = j - 1;
      allFailures.push({
        title: clipLine(code ? `error[${code}]: ${msg}` : `error: ${msg}`),
        ...(location ? { location } : {}),
        detail,
      });
      continue;
    }

    // 2. Cargo test failure stdout blocks
    const stdoutMatch = CARGO_TEST_STDOUT_RE.exec(line.trim());
    if (stdoutMatch) {
      const testName = stdoutMatch[1]!.trim();
      seenFailedTests.add(testName);
      let location: string | undefined;
      const detail: string[] = [];
      let j = i + 1;
      while (j < lines.length) {
        const next = lines[j]!;
        const trimmed = next.trim();
        if (
          CARGO_TEST_STDOUT_RE.test(trimmed) ||
          trimmed === "failures:" ||
          CARGO_TEST_RESULT_RE.test(trimmed)
        ) {
          break;
        }
        if (trimmed.length > 0) {
          if (!location) {
            const panicLoc = /panicked at ([^:\s]+:\d+:\d+)/.exec(trimmed);
            if (panicLoc) location = panicLoc[1];
          }
          if (detail.length < maxDetailLines) {
            detail.push(clipLine(trimmed));
          }
        }
        j += 1;
      }
      i = j - 1;
      allFailures.push({
        title: clipLine(`test ${testName} FAILED`),
        ...(location ? { location } : {}),
        detail,
      });
    }
  }

  // Add any `test foo ... FAILED` lines that lacked a stdout block.
  for (const line of lines) {
    const failedMatch = CARGO_TEST_FAILED_LINE_RE.exec(line.trim());
    if (failedMatch && !seenFailedTests.has(failedMatch[1]!.trim())) {
      allFailures.push({
        title: clipLine(`test ${failedMatch[1]!.trim()} FAILED`),
        detail: [],
      });
    }
  }

  if (allFailures.length === 0) {
    const generic = filterGeneric(clean, false, maxFailures, maxDetailLines);
    return {
      summary: testResultLines.slice(-2).join(" | ") || generic.summary,
      failures: generic.failures,
      totalFailures: generic.totalFailures,
      tail: generic.tail,
    };
  }

  const baseSummary =
    testResultLines.length > 0
      ? testResultLines.slice(-2).join(" | ")
      : `cargo: ${allFailures.length} error(s)`;
  return {
    summary: warningCount > 0 ? `${baseSummary} (${warningCount} warning(s))` : baseSummary,
    failures: allFailures.slice(0, maxFailures),
    totalFailures: allFailures.length,
  };
}

function filterOxlint(
  clean: string,
  ok: boolean,
  maxFailures: number,
  maxDetailLines: number,
): {
  readonly summary: string;
  readonly failures: readonly FilteredLogFailure[];
  readonly totalFailures: number;
  readonly tail?: readonly string[] | undefined;
} {
  const lines = clean.split("\n");
  let summaryLine: string | undefined;
  for (let i = lines.length - 1; i >= 0; i -= 1) {
    const trimmed = lines[i]!.trim();
    if (OXLINT_SUMMARY_RE.test(trimmed)) {
      summaryLine = trimmed;
      break;
    }
  }

  if (ok) {
    return {
      summary: summaryLine ?? "oxlint: 0 errors",
      failures: [],
      totalFailures: 0,
    };
  }

  const allFailures: FilteredLogFailure[] = [];
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i]!;
    const match = OXLINT_ERROR_LINE_RE.exec(line);
    if (!match) continue;
    const title = clipLine(match[1]!.trim());
    let location: string | undefined;
    const detail: string[] = [];
    let j = i + 1;
    while (j < lines.length) {
      const next = lines[j]!;
      const trimmed = next.trim();
      if (
        trimmed.length === 0 ||
        OXLINT_ERROR_LINE_RE.test(next) ||
        /^\s*!\s+/.test(next) ||
        OXLINT_SUMMARY_RE.test(trimmed)
      ) {
        break;
      }
      const locMatch = OXLINT_LOC_RE.exec(next);
      if (locMatch) {
        if (!location) location = locMatch[1]!.trim();
        j += 1;
        continue;
      }
      if (/^[╰└]─/.test(trimmed)) {
        j += 1;
        continue;
      }
      if (detail.length < Math.min(maxDetailLines, 4)) {
        detail.push(clipLine(trimmed));
      }
      j += 1;
    }
    i = j - 1;
    allFailures.push({
      title,
      ...(location ? { location } : {}),
      detail,
    });
  }

  if (allFailures.length === 0) {
    const generic = filterGeneric(clean, false, maxFailures, maxDetailLines);
    return {
      summary: summaryLine ?? generic.summary,
      failures: generic.failures,
      totalFailures: generic.totalFailures,
      tail: generic.tail,
    };
  }

  return {
    summary: summaryLine ?? `oxlint: ${allFailures.length} error(s)`,
    failures: allFailures.slice(0, maxFailures),
    totalFailures: allFailures.length,
  };
}

function filterNodeTest(
  clean: string,
  ok: boolean,
  maxFailures: number,
  maxDetailLines: number,
): {
  readonly summary: string;
  readonly failures: readonly FilteredLogFailure[];
  readonly totalFailures: number;
  readonly tail?: readonly string[] | undefined;
} {
  const lines = clean.split("\n");
  const metrics: string[] = [];
  for (const line of lines) {
    const trimmed = line.trim();
    if (/^ℹ\s+(?:tests|suites|pass|fail|duration_ms)\s+\S/.test(trimmed)) {
      metrics.push(trimmed.replace(/^ℹ\s+/, ""));
    }
  }
  const latestSummary = metrics.slice(-5).join(" | ");
  if (ok) {
    return {
      summary: latestSummary ? `node --test: ${latestSummary}` : "node --test: passed",
      failures: [],
      totalFailures: 0,
    };
  }

  const allFailures: FilteredLogFailure[] = [];
  const failSectionIdx = lines.findIndex((line) => line.trim() === "✖ failing tests:");
  const scanLines = failSectionIdx >= 0 ? lines.slice(failSectionIdx + 1) : lines;
  let pendingLocation: string | undefined;
  let i = 0;
  while (i < scanLines.length) {
    const trimmed = scanLines[i]!.trim();
    const locMatch = /^test at\s+(.+)$/.exec(trimmed);
    if (locMatch) {
      pendingLocation = locMatch[1]!.trim();
      i += 1;
      continue;
    }
    const failMatch = /^✖\s+(.+)$/.exec(trimmed);
    if (!failMatch) {
      i += 1;
      continue;
    }
    const title = clipLine(failMatch[1]!.trim());
    let location = pendingLocation;
    pendingLocation = undefined;
    const detail: string[] = [];
    i += 1;
    while (i < scanLines.length) {
      const next = scanLines[i]!.trim();
      if (
        next.startsWith("test at ") ||
        next.startsWith("✖ ") ||
        next.startsWith("✔ ") ||
        next.startsWith("ℹ ")
      ) {
        break;
      }
      if (!location && !next.includes("node:internal/")) {
        const stackLoc = /\(([^()\s]+:\d+:\d+)\)|^at\s+([^()\s]+:\d+:\d+)/.exec(next);
        if (stackLoc) {
          location = stackLoc[1] ?? stackLoc[2];
        }
      }
      if (next.length > 0 && !next.includes("node:internal/") && detail.length < maxDetailLines) {
        detail.push(clipLine(next));
      }
      i += 1;
    }
    allFailures.push({
      title,
      ...(location ? { location } : {}),
      detail,
    });
  }

  if (allFailures.length === 0) {
    const generic = filterGeneric(clean, false, maxFailures, maxDetailLines);
    return {
      summary: latestSummary ? `node --test: ${latestSummary}` : generic.summary,
      failures: generic.failures,
      totalFailures: generic.totalFailures,
      tail: generic.tail,
    };
  }

  return {
    summary: latestSummary
      ? `node --test: ${latestSummary}`
      : `node --test: ${allFailures.length} failure(s)`,
    failures: allFailures.slice(0, maxFailures),
    totalFailures: allFailures.length,
  };
}

const GENERIC_ERROR_LINE_RE =
  /\b(error|failed|failure|exception|panic|panicked|assertionerror|typeerror|syntaxerror|referenceerror|enoent|eaddrinuse)\b/i;

function filterGeneric(
  clean: string,
  ok: boolean,
  maxFailures: number,
  maxDetailLines: number,
): {
  readonly summary: string;
  readonly failures: readonly FilteredLogFailure[];
  readonly totalFailures: number;
  readonly tail?: readonly string[] | undefined;
} {
  const nonEmpty = splitNonEmptyLines(clean);
  if (ok) {
    const tail = nonEmpty.slice(-MAX_TAIL_LINES_PASS).map((line) => clipLine(line));
    return {
      summary: tail.at(-1) ?? "ok (no output)",
      failures: [],
      totalFailures: 0,
      ...(tail.length > 0 ? { tail } : {}),
    };
  }

  const allFailures: FilteredLogFailure[] = [];
  const seen = new Set<string>();
  for (let i = 0; i < nonEmpty.length; i += 1) {
    const line = nonEmpty[i]!;
    if (!GENERIC_ERROR_LINE_RE.test(line)) continue;
    const title = clipLine(line.trim());
    if (seen.has(title)) continue;
    seen.add(title);
    const detail: string[] = [];
    for (let k = 1; k <= Math.min(maxDetailLines, 3) && i + k < nonEmpty.length; k += 1) {
      const ctx = nonEmpty[i + k]!.trim();
      if (GENERIC_ERROR_LINE_RE.test(ctx)) break;
      detail.push(clipLine(ctx));
    }
    allFailures.push({ title, detail });
  }

  const tail = nonEmpty.slice(-MAX_TAIL_LINES_FAIL).map((line) => clipLine(line));
  return {
    summary: allFailures[0]?.title ?? tail.at(-1) ?? "command failed (no output)",
    failures: allFailures.slice(0, maxFailures),
    totalFailures: allFailures.length,
    ...(tail.length > 0 ? { tail } : {}),
  };
}

export function filterCheckLog(input: FilterCheckLogInput): FilteredCheckLogResult {
  const rawCombined =
    input.stdout && input.stderr
      ? `${input.stdout}\n${input.stderr}`
      : input.stdout || input.stderr || "";
  const clean = normalizeText(rawCombined);
  const timedOut = input.timedOut === true;
  const ok = !timedOut && input.exitCode === 0;
  const runner: CheckLogRunnerKind =
    input.runner && input.runner !== "auto"
      ? input.runner
      : detectCheckLogRunner(input.command, input.args ?? [], clean);
  const maxFailures = Math.max(1, Math.min(input.maxFailures ?? DEFAULT_MAX_FAILURES, 100));
  const maxDetailLines = Math.max(
    1,
    Math.min(input.maxDetailLinesPerFailure ?? DEFAULT_MAX_DETAIL_LINES, 12),
  );

  const extracted =
    runner === "vitest"
      ? filterVitest(clean, ok, maxFailures, maxDetailLines)
      : runner === "node-test"
        ? filterNodeTest(clean, ok, maxFailures, maxDetailLines)
        : runner === "tsc"
          ? filterTsc(clean, ok, maxFailures, maxDetailLines)
          : runner === "cargo"
            ? filterCargo(clean, ok, maxFailures, maxDetailLines)
            : runner === "oxlint"
              ? filterOxlint(clean, ok, maxFailures, maxDetailLines)
              : filterGeneric(clean, ok, maxFailures, maxDetailLines);

  const summary = timedOut ? `timed out: ${extracted.summary}` : extracted.summary;

  const filteredPayload = {
    summary,
    failures: extracted.failures,
    ...(extracted.tail ? { tail: extracted.tail } : {}),
  };
  const rawChars = rawCombined.length;
  const filteredChars = JSON.stringify(filteredPayload).length;
  const reductionPct =
    rawChars > 0 ? Math.max(0, Math.round(((rawChars - filteredChars) / rawChars) * 1000) / 10) : 0;

  return {
    ok,
    exitCode: input.exitCode,
    timedOut,
    runner,
    summary,
    rawChars,
    filteredChars,
    reductionPct,
    totalFailures: extracted.totalFailures,
    truncatedFailures: extracted.totalFailures > extracted.failures.length,
    failures: extracted.failures,
    ...(extracted.tail ? { tail: extracted.tail } : {}),
  };
}
