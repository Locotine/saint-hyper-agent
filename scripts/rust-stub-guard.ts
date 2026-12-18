#!/usr/bin/env bun
// FILE: rust-stub-guard.ts
// Purpose: Fail when a production Rust crate answers an RPC with a stub — a constant
//          success payload that is empty (`{ ok: true }`, `{ items: [] }`, `{ available: false }`),
//          a wildcard arm that turns unknown methods into success, or `todo!()`/`unimplemented!()`.
//          AGENTS.md forbids these: a real handler or an explicit METHOD_NOT_FOUND/domain error.
// Layer: Repository check, run by `bun run verify:fast-harness` (the /verify gate) and
//        `bun run check:rust-stubs`.
//
// Known stubs that predate the guard live in `rust-stub-guard.baseline.json`. The baseline only
// shrinks: a new stub fails, and so does a listed one that is no longer a stub (remove it).
//
// Usage: bun scripts/rust-stub-guard.ts [--json] [--write-baseline]

import fs from "node:fs";
import path from "node:path";

const REPO_ROOT = path.resolve(import.meta.dirname, "..");
const CRATES_DIR = path.join(REPO_ROOT, "crates");
const BASELINE_PATH = path.join(import.meta.dirname, "rust-stub-guard.baseline.json");

/** A value that carries no data: what a stub returns. */
const EMPTY_VALUE =
  /^(?:\[\s*\]|\{\s*\}|""|null|Value::Null|serde_json::Value::Null|false|true|0|0\.0|Vec::<Value>::new\(\)|Vec::new\(\)|json!\(\s*(?:\[\s*\]|\{\s*\}|null)\s*\))$/;

/** `"a.b" | "c.d" => { RpcOutcome::Unary(Ok(json!({`, capturing the method names. */
const CONSTANT_ARM =
  /("[A-Za-z0-9_.]+"(?:\s*\|\s*"[A-Za-z0-9_.]+")*)\s*=>\s*(\{\s*)?(?:RpcOutcome::Unary\(\s*)?Ok\(\s*json!\(\s*\{/g;

/** `m if m.starts_with("x.") => ...Ok(` or `_ => ...Ok(`: unknown methods reported as success. */
const WILDCARD_SUCCESS_ARM =
  /^\s*(?:[a-z_][a-z0-9_]*\s+if\s+[^=\n]*(?:starts_with|ends_with|contains)\([^\n]*|_)\s*=>\s*(?:\{\s*)?(?:RpcOutcome::Unary\(\s*)?Ok\(/gm;

const PANIC_STUB = /\b(?:todo|unimplemented)!\s*\(/g;

export interface StubFinding {
  /** Stable identity used by the baseline: `<file>::<method>` or `<file>::<kind>@<snippet>`. */
  readonly id: string;
  readonly file: string;
  readonly line: number;
  readonly kind: "empty-success" | "wildcard-success" | "panic-stub";
  readonly snippet: string;
}

function lineOf(source: string, index: number): number {
  return source.slice(0, index).split("\n").length;
}

/** Production code only: drop `#[cfg(test)]` modules (they sit at the end of the file). */
function productionSource(source: string): string {
  const testModule = source.search(/#\[cfg\(test\)\]\s*\n\s*(?:pub\s+)?mod\s+\w+/);
  return testModule < 0 ? source : source.slice(0, testModule);
}

/** Index just past the `}` that closes the `{` at `openIndex`, honoring strings. */
function closeBrace(source: string, openIndex: number): number {
  let depth = 0;
  for (let i = openIndex; i < source.length; i += 1) {
    const char = source[i];
    if (char === '"') {
      for (i += 1; i < source.length && source[i] !== '"'; i += 1) {
        if (source[i] === "\\") i += 1;
      }
      continue;
    }
    if (char === "{" || char === "[" || char === "(") depth += 1;
    if (char === "}" || char === "]" || char === ")") {
      depth -= 1;
      if (depth === 0) return i + 1;
    }
  }
  return -1;
}

/** Top-level `key: value` pairs of a json! object literal body. */
function topLevelValues(body: string): string[] | null {
  const parts: string[] = [];
  let depth = 0;
  let current = "";
  for (let i = 0; i < body.length; i += 1) {
    const char = body[i]!;
    if (char === '"') {
      const start = i;
      for (i += 1; i < body.length && body[i] !== '"'; i += 1) {
        if (body[i] === "\\") i += 1;
      }
      current += body.slice(start, i + 1);
      continue;
    }
    if ("{[(".includes(char)) depth += 1;
    if ("}])".includes(char)) depth -= 1;
    if (char === "," && depth === 0) {
      parts.push(current);
      current = "";
      continue;
    }
    current += char;
  }
  if (current.trim()) parts.push(current);
  const values: string[] = [];
  for (const part of parts) {
    const match = /^\s*"[^"]*"\s*:\s*([\s\S]*?)\s*$/.exec(part);
    if (!match) return null;
    values.push(match[1]!);
  }
  return values;
}

export function findStubs(relativeFile: string, rawSource: string): StubFinding[] {
  const source = productionSource(rawSource);
  const findings: StubFinding[] = [];

  for (const match of source.matchAll(CONSTANT_ARM)) {
    const objectOpen = match.index + match[0].length - 1;
    const objectClose = closeBrace(source, objectOpen);
    if (objectClose < 0) continue;
    // The arm must be nothing but this constant: `)))`, optional `,`, optional closing `}`.
    const rest = source.slice(objectClose, objectClose + 40);
    const armEnds = match[2]
      ? /^\s*\)\s*\)\s*\)?\s*\}/.test(rest)
      : /^\s*\)\s*\)\s*\)?\s*(?:,|\n\s*\})/.test(rest);
    if (!armEnds) continue;
    const values = topLevelValues(source.slice(objectOpen + 1, objectClose - 1));
    if (values === null || values.length === 0) continue;
    if (!values.every((value) => EMPTY_VALUE.test(value.replace(/\s+/g, " ").trim()))) continue;
    const methods = match[1]!.split("|").map((method) => method.trim().replaceAll('"', ""));
    for (const method of methods) {
      findings.push({
        id: `${relativeFile}::${method}`,
        file: relativeFile,
        line: lineOf(source, match.index),
        kind: "empty-success",
        snippet: source.slice(match.index, objectClose).replace(/\s+/g, " ").slice(0, 160),
      });
    }
  }

  for (const match of source.matchAll(WILDCARD_SUCCESS_ARM)) {
    const snippet = match[0].trim().replace(/\s+/g, " ");
    findings.push({
      id: `${relativeFile}::wildcard-success@${snippet.replace(/=>.*$/, "").trim()}`,
      file: relativeFile,
      line: lineOf(source, match.index),
      kind: "wildcard-success",
      snippet: snippet.slice(0, 160),
    });
  }

  for (const match of source.matchAll(PANIC_STUB)) {
    const line = lineOf(source, match.index);
    findings.push({
      id: `${relativeFile}::panic-stub@${line}`,
      file: relativeFile,
      line,
      kind: "panic-stub",
      snippet: source.split("\n")[line - 1]!.trim().slice(0, 160),
    });
  }
  return findings;
}

function walkRustSources(dir: string, out: string[]): void {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === "target" || entry.name === "tests" || entry.name === "benches") continue;
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) walkRustSources(full, out);
    else if (
      entry.name.endsWith(".rs") &&
      !entry.name.endsWith("_test.rs") &&
      entry.name !== "tests.rs"
    ) {
      out.push(full);
    }
  }
}

interface Baseline {
  readonly description: string;
  readonly known: Record<string, string>;
}

function readBaseline(): Baseline {
  if (!fs.existsSync(BASELINE_PATH)) return { description: "", known: {} };
  return JSON.parse(fs.readFileSync(BASELINE_PATH, "utf8")) as Baseline;
}

function main(): void {
  const asJson = process.argv.includes("--json");
  const writeBaseline = process.argv.includes("--write-baseline");
  const files: string[] = [];
  for (const crate of fs.readdirSync(CRATES_DIR, { withFileTypes: true })) {
    const src = path.join(CRATES_DIR, crate.name, "src");
    if (crate.isDirectory() && fs.existsSync(src)) walkRustSources(src, files);
  }
  const findings = files.flatMap((file) =>
    findStubs(
      path.relative(REPO_ROOT, file).split(path.sep).join("/"),
      fs.readFileSync(file, "utf8"),
    ),
  );
  const baseline = readBaseline();

  if (writeBaseline) {
    const known: Record<string, string> = {};
    for (const finding of findings) {
      known[finding.id] =
        baseline.known[finding.id] ?? "TODO: implement for real or return METHOD_NOT_FOUND";
    }
    fs.writeFileSync(
      BASELINE_PATH,
      `${JSON.stringify(
        {
          description:
            "Stubs that predate scripts/rust-stub-guard.ts. Only remove entries: fix the handler (real behavior or METHOD_NOT_FOUND) and delete its line. Never add one.",
          known: Object.fromEntries(
            Object.entries(known).toSorted(([a], [b]) => a.localeCompare(b)),
          ),
        },
        null,
        2,
      )}\n`,
    );
    console.log(
      `Wrote ${Object.keys(known).length} entries to ${path.relative(REPO_ROOT, BASELINE_PATH)}`,
    );
    return;
  }

  const found = new Set(findings.map((finding) => finding.id));
  const fresh = findings.filter((finding) => !(finding.id in baseline.known));
  const fixed = Object.keys(baseline.known).filter((id) => !found.has(id));

  if (asJson) {
    console.log(
      JSON.stringify({ fresh, fixed, knownCount: Object.keys(baseline.known).length }, null, 2),
    );
  } else {
    for (const finding of fresh) {
      console.error(
        `[STUB] ${finding.file}:${finding.line} ${finding.kind}\n    ${finding.snippet}`,
      );
    }
    for (const id of fixed) {
      console.error(
        `[BASELINE] ${id} is no longer a stub: delete it from scripts/rust-stub-guard.baseline.json`,
      );
    }
    const debt = Object.keys(baseline.known).length - fixed.length;
    console.log(
      `${files.length} Rust files: ${fresh.length} new stub(s), ${fixed.length} stale baseline entr${fixed.length === 1 ? "y" : "ies"}, ${debt} known stub(s) left to fix.`,
    );
    if (fresh.length > 0) {
      console.error(
        "Stubs are not allowed (AGENTS.md): implement the handler against the database, filesystem, git/CLI or OS, or return METHOD_NOT_FOUND / a domain error.",
      );
    }
  }
  if (fresh.length > 0 || fixed.length > 0) process.exit(1);
}

if (import.meta.main ?? process.argv[1] === import.meta.filename) main();
