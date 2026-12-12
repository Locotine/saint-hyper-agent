// FILE: outline.ts
// Purpose: Structural code outline (imports + symbol signatures/spans) and fast
//          syntax validation for the TypeScript Fast Tools fallback engine.
// Layer: Fast Tools core

import path from "node:path";
import ts from "typescript";

import type {
  FastToolsOutlineSymbol,
  FastToolsSyntaxError,
  FastToolsSyntaxResult,
} from "@saint/contracts";
import { formatAnchor } from "./hashline.ts";

export type FastToolsLanguage =
  | "typescript"
  | "tsx"
  | "javascript"
  | "jsx"
  | "rust"
  | "python"
  | "json"
  | "jsonc"
  | "toml";

export function detectFastToolsLanguage(filePath: string): FastToolsLanguage | null {
  const ext = path.extname(filePath).toLowerCase();
  switch (ext) {
    case ".ts":
    case ".mts":
    case ".cts":
      return "typescript";
    case ".tsx":
      return "tsx";
    case ".js":
    case ".mjs":
    case ".cjs":
      return "javascript";
    case ".jsx":
      return "jsx";
    case ".rs":
      return "rust";
    case ".py":
      return "python";
    case ".json":
      return "json";
    case ".jsonc":
      return "jsonc";
    case ".toml":
      return "toml";
    default:
      return null;
  }
}

export interface OutlineExtractionResult {
  readonly language: FastToolsLanguage | null;
  readonly imports: string[];
  readonly symbols: FastToolsOutlineSymbol[];
}

function summarizeSignature(lineText: string): string {
  const trimmed = lineText.trim();
  const cut = trimmed.replace(/\s*\{.*$/, "").trim();
  const base = cut.length > 0 ? cut : trimmed;
  return base.length > 160 ? `${base.slice(0, 157)}...` : base;
}

function tsScriptKindFor(lang: FastToolsLanguage): ts.ScriptKind {
  switch (lang) {
    case "tsx":
      return ts.ScriptKind.TSX;
    case "jsx":
      return ts.ScriptKind.JSX;
    case "javascript":
      return ts.ScriptKind.JS;
    default:
      return ts.ScriptKind.TS;
  }
}

function extractTsOutline(
  filePath: string,
  text: string,
  lines: readonly string[],
  language: "typescript" | "tsx" | "javascript" | "jsx",
): OutlineExtractionResult {
  const sourceFile = ts.createSourceFile(
    filePath,
    text,
    ts.ScriptTarget.Latest,
    true,
    tsScriptKindFor(language),
  );
  const imports: string[] = [];
  const symbols: FastToolsOutlineSymbol[] = [];

  const lineOf = (pos: number): number => sourceFile.getLineAndCharacterOfPosition(pos).line + 1;

  const pushSymbol = (kind: string, name: string, node: ts.Node) => {
    const startPos = node.getStart(sourceFile);
    const endPos = Math.max(startPos, node.getEnd() - 1);
    const startLine = lineOf(startPos);
    const endLine = Math.max(startLine, lineOf(endPos));
    const lineText = lines[startLine - 1] ?? "";
    symbols.push({
      kind,
      name,
      signature: summarizeSignature(lineText),
      startLine,
      endLine,
      anchor: formatAnchor(startLine, lineText),
    });
  };

  for (const stmt of sourceFile.statements) {
    if (ts.isImportDeclaration(stmt) || ts.isImportEqualsDeclaration(stmt)) {
      const startLine = lineOf(stmt.getStart(sourceFile));
      const raw = (lines[startLine - 1] ?? "").trim();
      if (raw && imports.length < 80) {
        imports.push(raw);
      }
      continue;
    }

    if (ts.isFunctionDeclaration(stmt) && stmt.name) {
      pushSymbol("function", stmt.name.text, stmt);
    } else if (ts.isClassDeclaration(stmt) && stmt.name) {
      const className = stmt.name.text;
      pushSymbol("class", className, stmt);
      for (const member of stmt.members) {
        if (
          (ts.isMethodDeclaration(member) ||
            ts.isGetAccessorDeclaration(member) ||
            ts.isSetAccessorDeclaration(member)) &&
          member.name &&
          ts.isIdentifier(member.name)
        ) {
          pushSymbol("method", `${className}.${member.name.text}`, member);
        }
      }
    } else if (ts.isInterfaceDeclaration(stmt)) {
      pushSymbol("interface", stmt.name.text, stmt);
    } else if (ts.isTypeAliasDeclaration(stmt)) {
      pushSymbol("type", stmt.name.text, stmt);
    } else if (ts.isEnumDeclaration(stmt)) {
      pushSymbol("enum", stmt.name.text, stmt);
    } else if (ts.isVariableStatement(stmt)) {
      const isExported =
        stmt.modifiers?.some((modifier) => modifier.kind === ts.SyntaxKind.ExportKeyword) ?? false;
      for (const decl of stmt.declarationList.declarations) {
        if (!ts.isIdentifier(decl.name)) continue;
        const init = decl.initializer;
        const isFunctionLike =
          init !== undefined && (ts.isArrowFunction(init) || ts.isFunctionExpression(init));
        if (isFunctionLike || isExported) {
          pushSymbol(isFunctionLike ? "function" : "const", decl.name.text, stmt);
        }
      }
    }
  }

  return { language, imports, symbols };
}

function findBraceBlockEndLine(lines: readonly string[], startIndex: number): number {
  let depth = 0;
  let seenOpen = false;
  for (let i = startIndex; i < lines.length; i += 1) {
    const line = lines[i]!;
    for (let j = 0; j < line.length; j += 1) {
      const ch = line[j];
      if (ch === "{") {
        depth += 1;
        seenOpen = true;
      } else if (ch === "}") {
        depth -= 1;
        if (seenOpen && depth <= 0) {
          return i + 1;
        }
      }
    }
    if (!seenOpen && line.trimEnd().endsWith(";")) {
      return i + 1;
    }
  }
  return startIndex + 1;
}

function extractRustOutline(lines: readonly string[]): OutlineExtractionResult {
  const imports: string[] = [];
  const symbols: FastToolsOutlineSymbol[] = [];
  for (let i = 0; i < lines.length; i += 1) {
    const raw = lines[i]!;
    const trimmed = raw.trim();
    if (/^(?:pub(?:\([^)]*\))?\s+)?use\s+/.test(trimmed)) {
      if (imports.length < 80) imports.push(trimmed);
      continue;
    }
    if (raw.startsWith(" ") || raw.startsWith("\t")) continue;
    const match =
      /^(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(fn|struct|enum|trait|type|const|mod|impl)\s+([A-Za-z_][A-Za-z0-9_]*)/.exec(
        trimmed,
      );
    if (!match) continue;
    const rawKind = match[1]!;
    const name = match[2]!;
    const kind = rawKind === "fn" ? "function" : rawKind;
    const startLine = i + 1;
    const endLine = findBraceBlockEndLine(lines, i);
    symbols.push({
      kind,
      name,
      signature: summarizeSignature(raw),
      startLine,
      endLine,
      anchor: formatAnchor(startLine, raw),
    });
  }
  return { language: "rust", imports, symbols };
}

function extractPythonOutline(lines: readonly string[]): OutlineExtractionResult {
  const imports: string[] = [];
  const symbols: FastToolsOutlineSymbol[] = [];
  for (let i = 0; i < lines.length; i += 1) {
    const raw = lines[i]!;
    const trimmed = raw.trim();
    if (/^(?:import|from)\s+/.test(trimmed) && !raw.startsWith(" ") && !raw.startsWith("\t")) {
      if (imports.length < 80) imports.push(trimmed);
      continue;
    }
    const match = /^([ \t]*)(?:async\s+)?(def|class)\s+([A-Za-z_][A-Za-z0-9_]*)/.exec(raw);
    if (!match) continue;
    const indent = match[1]!.length;
    const kind = match[2] === "class" ? "class" : indent > 0 ? "method" : "function";
    const name = match[3]!;
    let endLine = i + 1;
    for (let j = i + 1; j < lines.length; j += 1) {
      const next = lines[j]!;
      if (next.trim().length === 0) continue;
      const nextIndent = next.length - next.trimStart().length;
      if (nextIndent <= indent) break;
      endLine = j + 1;
    }
    symbols.push({
      kind,
      name,
      signature: summarizeSignature(raw),
      startLine: i + 1,
      endLine,
      anchor: formatAnchor(i + 1, raw),
    });
  }
  return { language: "python", imports, symbols };
}

export function extractOutline(
  filePath: string,
  text: string,
  lines: readonly string[],
): OutlineExtractionResult {
  const language = detectFastToolsLanguage(filePath);
  if (
    language === "typescript" ||
    language === "tsx" ||
    language === "javascript" ||
    language === "jsx"
  ) {
    return extractTsOutline(filePath, text, lines, language);
  }
  if (language === "rust") {
    return extractRustOutline(lines);
  }
  if (language === "python") {
    return extractPythonOutline(lines);
  }
  return { language, imports: [], symbols: [] };
}

export function stripJsonCommentsForValidation(raw: string): string {
  const chars = Array.from(raw);
  let inString = false;
  let escaped = false;
  for (let i = 0; i < chars.length; i += 1) {
    const ch = chars[i]!;
    if (inString) {
      if (escaped) {
        escaped = false;
      } else if (ch === "\\") {
        escaped = true;
      } else if (ch === '"') {
        inString = false;
      }
      continue;
    }
    if (ch === '"') {
      inString = true;
      continue;
    }
    if (ch === "/" && chars[i + 1] === "/") {
      chars[i] = " ";
      chars[i + 1] = " ";
      i += 2;
      while (i < chars.length && chars[i] !== "\n" && chars[i] !== "\r") {
        chars[i] = " ";
        i += 1;
      }
      continue;
    }
    if (ch === "/" && chars[i + 1] === "*") {
      chars[i] = " ";
      chars[i + 1] = " ";
      i += 2;
      while (i < chars.length) {
        if (chars[i] === "*" && chars[i + 1] === "/") {
          chars[i] = " ";
          chars[i + 1] = " ";
          i += 1;
          break;
        }
        if (chars[i] !== "\n" && chars[i] !== "\r") {
          chars[i] = " ";
        }
        i += 1;
      }
    }
  }
  // Strip trailing commas before } or ]
  return chars.join("").replace(/,(\s*[}\]])/g, " $1");
}

export function checkSyntaxTsFallback(filePath: string, text: string): FastToolsSyntaxResult {
  const language = detectFastToolsLanguage(filePath);
  if (
    language === "typescript" ||
    language === "tsx" ||
    language === "javascript" ||
    language === "jsx"
  ) {
    const sourceFile = ts.createSourceFile(
      filePath,
      text,
      ts.ScriptTarget.Latest,
      true,
      tsScriptKindFor(language),
    );
    const parseDiagnostics =
      (sourceFile as ts.SourceFile & { readonly parseDiagnostics?: readonly ts.Diagnostic[] })
        .parseDiagnostics ?? [];
    const errors: FastToolsSyntaxError[] = parseDiagnostics.slice(0, 20).map((diag) => {
      const startOffset = diag.start ?? 0;
      const endOffset = startOffset + (diag.length ?? 0);
      const start = sourceFile.getLineAndCharacterOfPosition(startOffset);
      const end = sourceFile.getLineAndCharacterOfPosition(Math.min(text.length, endOffset));
      return {
        line: start.line + 1,
        column: start.character + 1,
        endLine: end.line + 1,
        endColumn: end.character + 1,
        message: ts.flattenDiagnosticMessageText(diag.messageText, " "),
      };
    });
    return {
      checked: true,
      language,
      ok: errors.length === 0,
      errors,
    };
  }

  if (language === "json" || language === "jsonc") {
    try {
      const normalized = text.startsWith("\uFEFF") ? text.slice(1) : text;
      JSON.parse(language === "jsonc" ? stripJsonCommentsForValidation(normalized) : normalized);
      return { checked: true, language, ok: true, errors: [] };
    } catch (cause) {
      return {
        checked: true,
        language,
        ok: false,
        errors: [
          {
            line: 1,
            column: 1,
            endLine: 1,
            endColumn: 1,
            message: cause instanceof Error ? cause.message : String(cause),
          },
        ],
      };
    }
  }

  return {
    checked: false,
    language,
    ok: true,
    errors: [],
  };
}
