// FILE: structured.ts
// Purpose: RFC 6901 JSON Pointer surgical format-preserving patcher for JSON,
//          JSONC (preserving comments/indentation), and TOML (preserving comments/tables).
// Layer: Fast Tools core

import path from "node:path";
import { parse as parseToml } from "smol-toml";

import type {
  FastToolsStructuredChange,
  FastToolsStructuredFormat,
  FastToolsStructuredOp,
} from "@saint/contracts";
import { FastToolsError } from "./paths.ts";

export function detectStructuredFormat(
  filePath: string,
  explicit?: FastToolsStructuredFormat,
): FastToolsStructuredFormat {
  if (explicit) return explicit;
  const ext = path.extname(filePath).toLowerCase();
  if (ext === ".toml") return "toml";
  if (ext === ".jsonc") return "jsonc";
  if (ext === ".json") {
    const base = path.basename(filePath).toLowerCase();
    if (base.startsWith("tsconfig") || base.startsWith("jsconfig")) {
      return "jsonc";
    }
    return "json";
  }
  throw new FastToolsError(
    "invalid_input",
    `Cannot infer structured format for "${filePath}"; pass format: "json" | "jsonc" | "toml".`,
  );
}

/** Parse RFC 6901 JSON Pointer ("/a/b~1c/0" -> ["a", "b/c", "0"]). */
export function parseJsonPointer(pointer: string): string[] {
  if (pointer === "") return [];
  if (!pointer.startsWith("/")) {
    throw new FastToolsError(
      "invalid_input",
      `JSON Pointer "${pointer}" must be empty or start with "/".`,
    );
  }
  return pointer
    .slice(1)
    .split("/")
    .map((segment) => segment.replaceAll("~1", "/").replaceAll("~0", "~"));
}

// ---------------------------------------------------------------------------
// Format-preserving JSON / JSONC CST parser & surgical patcher
// ---------------------------------------------------------------------------

interface JsonNode {
  readonly kind: "object" | "array" | "string" | "number" | "boolean" | "null";
  readonly start: number;
  readonly end: number;
  readonly value: unknown;
  readonly properties?: JsonPropertyNode[];
  readonly items?: JsonNode[];
}

interface JsonPropertyNode {
  readonly key: string;
  readonly keyStart: number;
  readonly keyEnd: number;
  readonly colonPos: number;
  readonly value: JsonNode;
  readonly propStart: number;
  readonly propEnd: number;
}

class JsoncParser {
  private pos = 0;

  constructor(
    private readonly text: string,
    private readonly allowComments: boolean,
  ) {}

  parse(): JsonNode {
    this.skipTrivia();
    const root = this.parseValue();
    this.skipTrivia();
    if (this.pos !== this.text.length) {
      throw new FastToolsError(
        "parse_error",
        `Unexpected trailing token at offset ${this.pos} in JSON.`,
      );
    }
    return root;
  }

  private skipTrivia(): void {
    const len = this.text.length;
    while (this.pos < len) {
      const ch = this.text[this.pos]!;
      if (ch === " " || ch === "\t" || ch === "\n" || ch === "\r") {
        this.pos += 1;
        continue;
      }
      if (this.allowComments && ch === "/" && this.text[this.pos + 1] === "/") {
        this.pos += 2;
        while (this.pos < len && this.text[this.pos] !== "\n") {
          this.pos += 1;
        }
        continue;
      }
      if (this.allowComments && ch === "/" && this.text[this.pos + 1] === "*") {
        this.pos += 2;
        const close = this.text.indexOf("*/", this.pos);
        if (close < 0) {
          throw new FastToolsError("parse_error", "Unterminated block comment in JSONC.");
        }
        this.pos = close + 2;
        continue;
      }
      break;
    }
  }

  private parseValue(): JsonNode {
    this.skipTrivia();
    const ch = this.text[this.pos];
    if (ch === "{") return this.parseObject();
    if (ch === "[") return this.parseArray();
    if (ch === '"') return this.parseStringNode();
    if (ch === "t" && this.text.startsWith("true", this.pos)) {
      const start = this.pos;
      this.pos += 4;
      return { kind: "boolean", start, end: this.pos, value: true };
    }
    if (ch === "f" && this.text.startsWith("false", this.pos)) {
      const start = this.pos;
      this.pos += 5;
      return { kind: "boolean", start, end: this.pos, value: false };
    }
    if (ch === "n" && this.text.startsWith("null", this.pos)) {
      const start = this.pos;
      this.pos += 4;
      return { kind: "null", start, end: this.pos, value: null };
    }
    if (ch !== undefined && (ch === "-" || (ch >= "0" && ch <= "9"))) {
      return this.parseNumber();
    }
    throw new FastToolsError("parse_error", `Unexpected token at offset ${this.pos} in JSON.`);
  }

  private parseStringNode(): JsonNode {
    const start = this.pos;
    if (this.text[this.pos] !== '"') {
      throw new FastToolsError("parse_error", `Expected string at offset ${this.pos}.`);
    }
    this.pos += 1;
    let escaped = false;
    while (this.pos < this.text.length) {
      const ch = this.text[this.pos]!;
      this.pos += 1;
      if (escaped) {
        escaped = false;
      } else if (ch === "\\") {
        escaped = true;
      } else if (ch === '"') {
        const raw = this.text.slice(start, this.pos);
        let decoded: string;
        try {
          decoded = JSON.parse(raw) as string;
        } catch (cause) {
          throw new FastToolsError(
            "parse_error",
            `Invalid string literal at offset ${start}: ${cause instanceof Error ? cause.message : String(cause)}`,
          );
        }
        return { kind: "string", start, end: this.pos, value: decoded };
      }
    }
    throw new FastToolsError("parse_error", `Unterminated string at offset ${start}.`);
  }

  private parseNumber(): JsonNode {
    const start = this.pos;
    const match = /^-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?/.exec(this.text.slice(start));
    if (!match) {
      throw new FastToolsError("parse_error", `Invalid number at offset ${start}.`);
    }
    this.pos += match[0].length;
    return { kind: "number", start, end: this.pos, value: Number(match[0]) };
  }

  private parseObject(): JsonNode {
    const start = this.pos;
    this.pos += 1; // '{'
    const properties: JsonPropertyNode[] = [];
    const obj: Record<string, unknown> = {};
    this.skipTrivia();
    while (this.pos < this.text.length && this.text[this.pos] !== "}") {
      const keyNode = this.parseStringNode();
      const key = keyNode.value as string;
      this.skipTrivia();
      if (this.text[this.pos] !== ":") {
        throw new FastToolsError("parse_error", `Expected ":" after key "${key}".`);
      }
      const colonPos = this.pos;
      this.pos += 1;
      const valueNode = this.parseValue();
      properties.push({
        key,
        keyStart: keyNode.start,
        keyEnd: keyNode.end,
        colonPos,
        value: valueNode,
        propStart: keyNode.start,
        propEnd: valueNode.end,
      });
      obj[key] = valueNode.value;
      this.skipTrivia();
      if (this.text[this.pos] === ",") {
        this.pos += 1;
        this.skipTrivia();
        if (this.allowComments && this.text[this.pos] === "}") {
          break;
        }
        if (!this.allowComments && this.text[this.pos] === "}") {
          throw new FastToolsError(
            "parse_error",
            `Trailing comma not allowed in strict JSON at offset ${this.pos}.`,
          );
        }
      } else if (this.text[this.pos] !== "}") {
        throw new FastToolsError(
          "parse_error",
          `Expected "," or "}" in object at offset ${this.pos}.`,
        );
      }
    }
    if (this.text[this.pos] !== "}") {
      throw new FastToolsError("parse_error", `Unterminated object starting at offset ${start}.`);
    }
    this.pos += 1;
    return { kind: "object", start, end: this.pos, value: obj, properties };
  }

  private parseArray(): JsonNode {
    const start = this.pos;
    this.pos += 1; // '['
    const items: JsonNode[] = [];
    const arr: unknown[] = [];
    this.skipTrivia();
    while (this.pos < this.text.length && this.text[this.pos] !== "]") {
      const item = this.parseValue();
      items.push(item);
      arr.push(item.value);
      this.skipTrivia();
      if (this.text[this.pos] === ",") {
        this.pos += 1;
        this.skipTrivia();
        if (this.allowComments && this.text[this.pos] === "]") {
          break;
        }
        if (!this.allowComments && this.text[this.pos] === "]") {
          throw new FastToolsError(
            "parse_error",
            `Trailing comma not allowed in strict JSON at offset ${this.pos}.`,
          );
        }
      } else if (this.text[this.pos] !== "]") {
        throw new FastToolsError(
          "parse_error",
          `Expected "," or "]" in array at offset ${this.pos}.`,
        );
      }
    }
    if (this.text[this.pos] !== "]") {
      throw new FastToolsError("parse_error", `Unterminated array starting at offset ${start}.`);
    }
    this.pos += 1;
    return { kind: "array", start, end: this.pos, value: arr, items };
  }
}

function detectIndentUnit(text: string): string {
  const match = /\r?\n([ \t]+)["{[\w]/.exec(text);
  if (!match) return "  ";
  const indent = match[1]!;
  return indent.startsWith("\t") ? "\t" : indent;
}

function detectLineIndentAt(text: string, offset: number): string {
  const lastNewline = text.lastIndexOf("\n", Math.max(0, offset - 1));
  const lineStart = lastNewline < 0 ? 0 : lastNewline + 1;
  let end = lineStart;
  while (end < text.length && (text[end] === " " || text[end] === "\t")) {
    end += 1;
  }
  return text.slice(lineStart, end);
}

function formatJsonValueAtIndent(
  value: unknown,
  baseIndent: string,
  indentUnit: string,
  eol: "\r\n" | "\n",
): string {
  const serialized = JSON.stringify(value, null, indentUnit);
  if (serialized === undefined) {
    throw new FastToolsError("invalid_input", "Structured value is not JSON-serializable.");
  }
  if (!serialized.includes("\n")) {
    return serialized;
  }
  return serialized
    .split("\n")
    .map((line, index) => (index === 0 ? line : `${baseIndent}${line}`))
    .join(eol);
}

function findNextComma(text: string, from: number, limit: number): number {
  let i = from;
  while (i < limit) {
    const ch = text[i]!;
    if (ch === ",") return i;
    if (ch === " " || ch === "\t" || ch === "\r" || ch === "\n") {
      i += 1;
      continue;
    }
    if (ch === "/" && text[i + 1] === "/") {
      const nl = text.indexOf("\n", i + 2);
      i = nl < 0 ? limit : nl + 1;
      continue;
    }
    if (ch === "/" && text[i + 1] === "*") {
      const close = text.indexOf("*/", i + 2);
      i = close < 0 ? limit : close + 2;
      continue;
    }
    break;
  }
  return -1;
}

function findPrevComma(text: string, before: number, floor: number): number {
  let i = before - 1;
  while (i >= floor) {
    const ch = text[i]!;
    if (ch === ",") return i;
    if (ch === " " || ch === "\t" || ch === "\r" || ch === "\n") {
      i -= 1;
      continue;
    }
    break;
  }
  return -1;
}

function lineStartOf(text: string, offset: number): number {
  const nl = text.lastIndexOf("\n", Math.max(0, offset - 1));
  return nl < 0 ? 0 : nl + 1;
}

function expandToFullLineRemoval(text: string, start: number, end: number): [number, number] {
  const ls = lineStartOf(text, start);
  const leading = text.slice(ls, start);
  if (/^[ \t]*$/.test(leading)) {
    let trailingEnd = end;
    while (trailingEnd < text.length && (text[trailingEnd] === " " || text[trailingEnd] === "\t")) {
      trailingEnd += 1;
    }
    if (text[trailingEnd] === "\r" && text[trailingEnd + 1] === "\n") {
      return [ls, trailingEnd + 2];
    }
    if (text[trailingEnd] === "\n") {
      return [ls, trailingEnd + 1];
    }
  }
  return [start, end];
}

function applySingleJsoncOp(
  text: string,
  allowComments: boolean,
  op: FastToolsStructuredOp,
  eol: "\r\n" | "\n",
): { readonly text: string; readonly change: FastToolsStructuredChange } {
  const tokens = parseJsonPointer(op.pointer);
  const root = new JsoncParser(text, allowComments).parse();
  const indentUnit = detectIndentUnit(text);

  if (tokens.length === 0) {
    if (op.op === "remove") {
      throw new FastToolsError("invalid_input", "Cannot remove the root document.");
    }
    const nextText = `${formatJsonValueAtIndent(op.value, "", indentUnit, eol)}${text.endsWith("\n") ? eol : ""}`;
    return {
      text: nextText,
      change: {
        pointer: op.pointer,
        op: "set",
        previousValue: root.value,
        newValue: op.value,
      },
    };
  }

  let parent: JsonNode = root;
  for (let i = 0; i < tokens.length - 1; i += 1) {
    const token = tokens[i]!;
    if (parent.kind === "object" && parent.properties) {
      const prop = parent.properties.find((entry) => entry.key === token);
      if (!prop) {
        throw new FastToolsError(
          "pointer_not_found",
          `Pointer parent segment "${token}" does not exist in "${op.pointer}".`,
        );
      }
      parent = prop.value;
    } else if (parent.kind === "array" && parent.items) {
      const idx = Number(token);
      if (!Number.isInteger(idx) || idx < 0 || idx >= parent.items.length) {
        throw new FastToolsError(
          "pointer_not_found",
          `Array index "${token}" out of bounds in "${op.pointer}".`,
        );
      }
      parent = parent.items[idx]!;
    } else {
      throw new FastToolsError(
        "pointer_not_found",
        `Cannot traverse into ${parent.kind} at "${token}" in "${op.pointer}".`,
      );
    }
  }

  const leaf = tokens[tokens.length - 1]!;

  if (parent.kind === "object" && parent.properties) {
    const existingIndex = parent.properties.findIndex((entry) => entry.key === leaf);
    const existing = existingIndex >= 0 ? parent.properties[existingIndex] : undefined;

    if (op.op === "set") {
      if (existing) {
        const valueIndent = detectLineIndentAt(text, existing.keyStart);
        const replacement = formatJsonValueAtIndent(op.value, valueIndent, indentUnit, eol);
        const nextText =
          text.slice(0, existing.value.start) + replacement + text.slice(existing.value.end);
        return {
          text: nextText,
          change: {
            pointer: op.pointer,
            op: "set",
            previousValue: existing.value.value,
            newValue: op.value,
          },
        };
      }

      const closeBrace = parent.end - 1;
      const isMultiline = text.slice(parent.start, parent.end).includes("\n");
      const parentIndent = detectLineIndentAt(text, parent.start);
      const childIndent =
        parent.properties.length > 0
          ? detectLineIndentAt(text, parent.properties[parent.properties.length - 1]!.keyStart)
          : `${parentIndent}${indentUnit}`;
      const formattedVal = formatJsonValueAtIndent(
        op.value,
        isMultiline ? childIndent : "",
        indentUnit,
        eol,
      );
      const entryText = `${JSON.stringify(leaf)}: ${formattedVal}`;

      if (parent.properties.length === 0) {
        const replacement = isMultiline
          ? `{${eol}${childIndent}${entryText}${eol}${parentIndent}}`
          : `{ ${entryText} }`;
        return {
          text: text.slice(0, parent.start) + replacement + text.slice(parent.end),
          change: { pointer: op.pointer, op: "set", newValue: op.value },
        };
      }

      const lastProp = parent.properties[parent.properties.length - 1]!;
      const existingTrailingComma = findNextComma(text, lastProp.propEnd, closeBrace);
      if (isMultiline) {
        if (existingTrailingComma >= 0) {
          const insertPos = existingTrailingComma + 1;
          const nextText =
            text.slice(0, insertPos) + `${eol}${childIndent}${entryText},` + text.slice(insertPos);
          return {
            text: nextText,
            change: { pointer: op.pointer, op: "set", newValue: op.value },
          };
        }
        const nextText =
          text.slice(0, lastProp.propEnd) +
          `,${eol}${childIndent}${entryText}` +
          text.slice(lastProp.propEnd);
        return {
          text: nextText,
          change: { pointer: op.pointer, op: "set", newValue: op.value },
        };
      }
      const nextText =
        text.slice(0, lastProp.propEnd) + `, ${entryText}` + text.slice(lastProp.propEnd);
      return {
        text: nextText,
        change: { pointer: op.pointer, op: "set", newValue: op.value },
      };
    }

    // op.op === "remove" on object
    if (!existing) {
      throw new FastToolsError(
        "pointer_not_found",
        `Pointer "${op.pointer}" does not exist to remove.`,
      );
    }
    const nextComma = findNextComma(text, existing.propEnd, parent.end - 1);
    let removeStart = existing.propStart;
    let removeEnd = existing.propEnd;
    if (nextComma >= 0) {
      removeEnd = nextComma + 1;
    } else if (existingIndex > 0) {
      const prevProp = parent.properties[existingIndex - 1]!;
      const prevComma = findPrevComma(text, existing.propStart, prevProp.propEnd);
      if (prevComma >= 0) {
        removeStart = prevComma;
      }
    }
    const [cutStart, cutEnd] =
      nextComma >= 0
        ? expandToFullLineRemoval(text, removeStart, removeEnd)
        : [removeStart, removeEnd];
    const nextText = text.slice(0, cutStart) + text.slice(cutEnd);
    return {
      text: nextText,
      change: {
        pointer: op.pointer,
        op: "remove",
        previousValue: existing.value.value,
      },
    };
  }

  if (parent.kind === "array" && parent.items) {
    const closeBracket = parent.end - 1;
    if (op.op === "set" && leaf === "-") {
      const isMultiline = text.slice(parent.start, parent.end).includes("\n");
      const parentIndent = detectLineIndentAt(text, parent.start);
      const childIndent =
        parent.items.length > 0
          ? detectLineIndentAt(text, parent.items[parent.items.length - 1]!.start)
          : `${parentIndent}${indentUnit}`;
      const formattedVal = formatJsonValueAtIndent(
        op.value,
        isMultiline ? childIndent : "",
        indentUnit,
        eol,
      );
      if (parent.items.length === 0) {
        const replacement = isMultiline
          ? `[${eol}${childIndent}${formattedVal}${eol}${parentIndent}]`
          : `[${formattedVal}]`;
        return {
          text: text.slice(0, parent.start) + replacement + text.slice(parent.end),
          change: { pointer: op.pointer, op: "set", newValue: op.value },
        };
      }
      const lastItem = parent.items[parent.items.length - 1]!;
      const existingComma = findNextComma(text, lastItem.end, closeBracket);
      const insertText = isMultiline
        ? existingComma >= 0
          ? `${eol}${childIndent}${formattedVal},`
          : `,${eol}${childIndent}${formattedVal}`
        : `, ${formattedVal}`;
      const insertPos = existingComma >= 0 ? existingComma + 1 : lastItem.end;
      return {
        text: text.slice(0, insertPos) + insertText + text.slice(insertPos),
        change: { pointer: op.pointer, op: "set", newValue: op.value },
      };
    }

    const idx = Number(leaf);
    if (!Number.isInteger(idx) || idx < 0 || idx >= parent.items.length) {
      throw new FastToolsError(
        "pointer_not_found",
        `Array index "${leaf}" out of bounds in "${op.pointer}".`,
      );
    }
    const targetItem = parent.items[idx]!;
    if (op.op === "set") {
      const itemIndent = detectLineIndentAt(text, targetItem.start);
      const replacement = formatJsonValueAtIndent(op.value, itemIndent, indentUnit, eol);
      return {
        text: text.slice(0, targetItem.start) + replacement + text.slice(targetItem.end),
        change: {
          pointer: op.pointer,
          op: "set",
          previousValue: targetItem.value,
          newValue: op.value,
        },
      };
    }
    const nextComma = findNextComma(text, targetItem.end, closeBracket);
    let removeStart = targetItem.start;
    let removeEnd = targetItem.end;
    if (nextComma >= 0) {
      removeEnd = nextComma + 1;
    } else if (idx > 0) {
      const prevComma = findPrevComma(text, targetItem.start, parent.items[idx - 1]!.end);
      if (prevComma >= 0) {
        removeStart = prevComma;
      }
    }
    const [cutStart, cutEnd] =
      nextComma >= 0
        ? expandToFullLineRemoval(text, removeStart, removeEnd)
        : [removeStart, removeEnd];
    return {
      text: text.slice(0, cutStart) + text.slice(cutEnd),
      change: {
        pointer: op.pointer,
        op: "remove",
        previousValue: targetItem.value,
      },
    };
  }

  throw new FastToolsError(
    "invalid_input",
    `Cannot ${op.op} "${op.pointer}" on a ${parent.kind} value.`,
  );
}

// ---------------------------------------------------------------------------
// Format-preserving TOML patcher (validates via smol-toml)
// ---------------------------------------------------------------------------

function formatTomlScalarOrInline(value: unknown): string {
  if (typeof value === "string") {
    return JSON.stringify(value);
  }
  if (typeof value === "number" || typeof value === "boolean") {
    return String(value);
  }
  if (Array.isArray(value)) {
    return `[${value.map((item) => formatTomlScalarOrInline(item)).join(", ")}]`;
  }
  if (value !== null && typeof value === "object") {
    const entries = Object.entries(value as Record<string, unknown>).map(
      ([k, v]) => `${formatTomlKeySegment(k)} = ${formatTomlScalarOrInline(v)}`,
    );
    return `{ ${entries.join(", ")} }`;
  }
  throw new FastToolsError("invalid_input", "TOML does not support null or undefined values.");
}

function formatTomlKeySegment(key: string): string {
  return /^[A-Za-z0-9_-]+$/.test(key) ? key : JSON.stringify(key);
}

function parseTomlKeyPath(raw: string): string[] {
  const parts: string[] = [];
  let i = 0;
  while (i < raw.length) {
    while (i < raw.length && (raw[i] === " " || raw[i] === "\t")) i += 1;
    if (i >= raw.length) break;
    if (raw[i] === '"') {
      const start = i;
      i += 1;
      let escaped = false;
      while (i < raw.length) {
        const ch = raw[i]!;
        i += 1;
        if (escaped) escaped = false;
        else if (ch === "\\") escaped = true;
        else if (ch === '"') break;
      }
      parts.push(JSON.parse(raw.slice(start, i)) as string);
    } else if (raw[i] === "'") {
      const start = i + 1;
      const close = raw.indexOf("'", start);
      if (close < 0) break;
      parts.push(raw.slice(start, close));
      i = close + 1;
    } else {
      const start = i;
      while (i < raw.length && raw[i] !== "." && raw[i] !== " " && raw[i] !== "\t") i += 1;
      parts.push(raw.slice(start, i));
    }
    while (i < raw.length && (raw[i] === " " || raw[i] === "\t")) i += 1;
    if (raw[i] === ".") i += 1;
  }
  return parts;
}

function readByPointer(
  root: unknown,
  tokens: readonly string[],
): { found: boolean; value: unknown } {
  let cursor: unknown = root;
  for (const token of tokens) {
    if (Array.isArray(cursor)) {
      const idx = Number(token);
      if (!Number.isInteger(idx) || idx < 0 || idx >= cursor.length) {
        return { found: false, value: undefined };
      }
      cursor = cursor[idx];
    } else if (cursor !== null && typeof cursor === "object") {
      if (!Object.prototype.hasOwnProperty.call(cursor, token)) {
        return { found: false, value: undefined };
      }
      cursor = (cursor as Record<string, unknown>)[token];
    } else {
      return { found: false, value: undefined };
    }
  }
  return { found: true, value: cursor };
}

function splitTomlAssignmentLine(line: string): { keyPart: string; commentPart: string } | null {
  let inDouble = false;
  let inSingle = false;
  let escaped = false;
  let eqPos = -1;
  for (let i = 0; i < line.length; i += 1) {
    const ch = line[i]!;
    if (inDouble) {
      if (escaped) escaped = false;
      else if (ch === "\\") escaped = true;
      else if (ch === '"') inDouble = false;
    } else if (inSingle) {
      if (ch === "'") inSingle = false;
    } else if (ch === '"') {
      inDouble = true;
    } else if (ch === "'") {
      inSingle = true;
    } else if (ch === "#") {
      break;
    } else if (ch === "=") {
      eqPos = i;
      break;
    }
  }
  if (eqPos < 0) return null;
  // Find trailing inline comment after value (single-line)
  let commentPos = -1;
  inDouble = false;
  inSingle = false;
  escaped = false;
  for (let i = eqPos + 1; i < line.length; i += 1) {
    const ch = line[i]!;
    if (inDouble) {
      if (escaped) escaped = false;
      else if (ch === "\\") escaped = true;
      else if (ch === '"') inDouble = false;
    } else if (inSingle) {
      if (ch === "'") inSingle = false;
    } else if (ch === '"') {
      inDouble = true;
    } else if (ch === "'") {
      inSingle = true;
    } else if (ch === "#") {
      commentPos = i;
      break;
    }
  }
  return {
    keyPart: line.slice(0, eqPos).trim(),
    commentPart: commentPos >= 0 ? ` ${line.slice(commentPos)}` : "",
  };
}

function applySingleTomlOp(
  text: string,
  op: FastToolsStructuredOp,
  eol: "\r\n" | "\n",
): { readonly text: string; readonly change: FastToolsStructuredChange } {
  let parsed: Record<string, unknown>;
  try {
    parsed = parseToml(text);
  } catch (cause) {
    throw new FastToolsError(
      "parse_error",
      `Failed to parse TOML: ${cause instanceof Error ? cause.message : String(cause)}`,
    );
  }
  const tokens = parseJsonPointer(op.pointer);
  if (tokens.length === 0) {
    throw new FastToolsError("invalid_input", "TOML patch pointer cannot be empty.");
  }
  const previous = readByPointer(parsed, tokens);
  const trailingNewline = text.endsWith("\n");
  const body = trailingNewline
    ? text.endsWith("\r\n")
      ? text.slice(0, -2)
      : text.slice(0, -1)
    : text;
  const lines = body.length === 0 ? [] : body.split(/\r?\n/);

  let currentSection: string[] = [];
  let matchingLineIndex = -1;
  let sectionLastLineIndex = -1;
  const targetSection = tokens.slice(0, -1);
  const targetLeaf = tokens[tokens.length - 1]!;

  for (let i = 0; i < lines.length; i += 1) {
    const trimmed = lines[i]!.trim();
    if (trimmed.length === 0 || trimmed.startsWith("#")) continue;
    if (trimmed.startsWith("[") && !trimmed.startsWith("[[")) {
      const close = trimmed.indexOf("]");
      if (close > 1) {
        currentSection = parseTomlKeyPath(trimmed.slice(1, close));
        if (
          currentSection.length === targetSection.length &&
          currentSection.every((seg, idx) => seg === targetSection[idx])
        ) {
          sectionLastLineIndex = i;
        }
      }
      continue;
    }
    if (trimmed.startsWith("[[")) {
      currentSection = ["__array_table__"];
      continue;
    }
    const assignment = splitTomlAssignmentLine(lines[i]!);
    if (!assignment) continue;
    const keyPath = [...currentSection, ...parseTomlKeyPath(assignment.keyPart)];
    if (
      currentSection.length === targetSection.length &&
      currentSection.every((seg, idx) => seg === targetSection[idx])
    ) {
      sectionLastLineIndex = i;
    }
    if (keyPath.length === tokens.length && keyPath.every((seg, idx) => seg === tokens[idx])) {
      matchingLineIndex = i;
    }
  }

  if (op.op === "remove") {
    if (!previous.found || matchingLineIndex < 0) {
      throw new FastToolsError(
        "pointer_not_found",
        `TOML key "${op.pointer}" was not found as a removable assignment.`,
      );
    }
    lines.splice(matchingLineIndex, 1);
  } else {
    const formattedValue = formatTomlScalarOrInline(op.value);
    if (matchingLineIndex >= 0) {
      const existing = splitTomlAssignmentLine(lines[matchingLineIndex]!)!;
      lines[matchingLineIndex] = `${existing.keyPart} = ${formattedValue}${existing.commentPart}`;
    } else if (sectionLastLineIndex >= 0) {
      lines.splice(
        sectionLastLineIndex + 1,
        0,
        `${formatTomlKeySegment(targetLeaf)} = ${formattedValue}`,
      );
    } else if (targetSection.length === 0) {
      let insertAt = lines.findIndex((line) => line.trim().startsWith("["));
      if (insertAt < 0) insertAt = lines.length;
      lines.splice(insertAt, 0, `${formatTomlKeySegment(targetLeaf)} = ${formattedValue}`);
    } else {
      if (lines.length > 0 && lines[lines.length - 1]!.trim().length > 0) {
        lines.push("");
      }
      lines.push(`[${targetSection.map(formatTomlKeySegment).join(".")}]`);
      lines.push(`${formatTomlKeySegment(targetLeaf)} = ${formattedValue}`);
    }
  }

  const nextText = lines.length === 0 ? "" : `${lines.join(eol)}${trailingNewline ? eol : ""}`;
  // Re-parse to guarantee the patched TOML is valid before writing.
  try {
    parseToml(nextText);
  } catch (cause) {
    throw new FastToolsError(
      "parse_error",
      `Patched TOML failed validation: ${cause instanceof Error ? cause.message : String(cause)}`,
    );
  }
  return {
    text: nextText,
    change: {
      pointer: op.pointer,
      op: op.op,
      ...(previous.found ? { previousValue: previous.value } : {}),
      ...(op.op === "set" ? { newValue: op.value } : {}),
    },
  };
}

export function applyStructuredOps(
  rawText: string,
  format: FastToolsStructuredFormat,
  ops: readonly FastToolsStructuredOp[],
): { readonly text: string; readonly changes: FastToolsStructuredChange[] } {
  const hasBom = rawText.startsWith("\uFEFF");
  let body = hasBom ? rawText.slice(1) : rawText;
  const crlfIdx = body.indexOf("\r\n");
  const lfIdx = body.indexOf("\n");
  const eol: "\r\n" | "\n" = crlfIdx >= 0 && (lfIdx < 0 || crlfIdx < lfIdx) ? "\r\n" : "\n";

  const changes: FastToolsStructuredChange[] = [];
  for (const op of ops) {
    if (format === "toml") {
      const result = applySingleTomlOp(body, op, eol);
      body = result.text;
      changes.push(result.change);
    } else {
      const result = applySingleJsoncOp(body, format === "jsonc", op, eol);
      body = result.text;
      changes.push(result.change);
    }
  }
  return {
    text: `${hasBom ? "\uFEFF" : ""}${body}`,
    changes,
  };
}
