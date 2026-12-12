// FILE: hashline.ts
// Purpose: Deterministic xxHash32-based line anchors (L#hh) and file ETags
//          guaranteed bit-for-bit identical between the TS engine and Rust host.
// Layer: Fast Tools core

import { FAST_TOOLS_ANCHOR_PATTERN } from "@saint/contracts";

const PRIME32_1 = 0x9e3779b1;
const PRIME32_2 = 0x85ebca77;
const PRIME32_3 = 0xc2b2ae3d;
const PRIME32_4 = 0x27d4eb2f;
const PRIME32_5 = 0x165667b1;

const BASE36_CHARS = "0123456789abcdefghijklmnopqrstuvwxyz";
const UTF8_ENCODER = new TextEncoder();

function rotl32(value: number, bits: number): number {
  return ((value << bits) | (value >>> (32 - bits))) >>> 0;
}

function readU32LE(bytes: Uint8Array, offset: number): number {
  return (
    (bytes[offset]! |
      (bytes[offset + 1]! << 8) |
      (bytes[offset + 2]! << 16) |
      (bytes[offset + 3]! << 24)) >>>
    0
  );
}

/**
 * Standard xxHash32 (32-bit unsigned) matching `xxhash_rust::xxh32::xxh32`.
 * Uses `Math.imul` throughout so 32-bit wrapping matches Rust `u32::wrapping_mul`.
 */
export function xxh32(bytes: Uint8Array, seed = 0): number {
  const len = bytes.length;
  let index = 0;
  let hash: number;

  if (len >= 16) {
    const limit = len - 16;
    let v1 = (seed + PRIME32_1 + PRIME32_2) >>> 0;
    let v2 = (seed + PRIME32_2) >>> 0;
    let v3 = seed >>> 0;
    let v4 = (seed - PRIME32_1) >>> 0;

    while (index <= limit) {
      v1 =
        Math.imul(
          rotl32((v1 + Math.imul(readU32LE(bytes, index), PRIME32_2)) >>> 0, 13),
          PRIME32_1,
        ) >>> 0;
      index += 4;
      v2 =
        Math.imul(
          rotl32((v2 + Math.imul(readU32LE(bytes, index), PRIME32_2)) >>> 0, 13),
          PRIME32_1,
        ) >>> 0;
      index += 4;
      v3 =
        Math.imul(
          rotl32((v3 + Math.imul(readU32LE(bytes, index), PRIME32_2)) >>> 0, 13),
          PRIME32_1,
        ) >>> 0;
      index += 4;
      v4 =
        Math.imul(
          rotl32((v4 + Math.imul(readU32LE(bytes, index), PRIME32_2)) >>> 0, 13),
          PRIME32_1,
        ) >>> 0;
      index += 4;
    }

    hash = (rotl32(v1, 1) + rotl32(v2, 7) + rotl32(v3, 12) + rotl32(v4, 18)) >>> 0;
  } else {
    hash = (seed + PRIME32_5) >>> 0;
  }

  hash = (hash + len) >>> 0;

  while (index + 4 <= len) {
    hash = (hash + Math.imul(readU32LE(bytes, index), PRIME32_3)) >>> 0;
    hash = Math.imul(rotl32(hash, 17), PRIME32_4) >>> 0;
    index += 4;
  }

  while (index < len) {
    hash = (hash + Math.imul(bytes[index]!, PRIME32_5)) >>> 0;
    hash = Math.imul(rotl32(hash, 11), PRIME32_1) >>> 0;
    index += 1;
  }

  hash ^= hash >>> 15;
  hash = Math.imul(hash, PRIME32_2) >>> 0;
  hash ^= hash >>> 13;
  hash = Math.imul(hash, PRIME32_3) >>> 0;
  hash ^= hash >>> 16;

  return hash >>> 0;
}

/** Trim trailing ASCII horizontal whitespace (' ', '\t', '\r') matching Rust host. */
export function trimTrailingLineWhitespace(line: string): string {
  let end = line.length;
  while (end > 0) {
    const ch = line.charCodeAt(end - 1);
    if (ch === 0x20 || ch === 0x09 || ch === 0x0d) {
      end -= 1;
    } else {
      break;
    }
  }
  return end === line.length ? line : line.slice(0, end);
}

/** Two-character lowercase base36 hash (`00`..`zz`) of a line ignoring trailing whitespace. */
export function computeLineHash(line: string): string {
  const normalized = trimTrailingLineWhitespace(line);
  const digest = xxh32(UTF8_ENCODER.encode(normalized), 0);
  const bucket = digest % 1296;
  const hi = Math.floor(bucket / 36);
  const lo = bucket % 36;
  return `${BASE36_CHARS[hi]}${BASE36_CHARS[lo]}`;
}

/** 16-char lowercase hex ETag computed from two independent xxHash32 seeds over raw file bytes. */
export function computeFileEtag(bytes: Uint8Array): string {
  const h1 = xxh32(bytes, 0);
  const h2 = xxh32(bytes, PRIME32_1);
  return `${h1.toString(16).padStart(8, "0")}${h2.toString(16).padStart(8, "0")}`;
}

export function formatAnchor(lineNumber: number, lineText: string): string {
  return `${lineNumber}#${computeLineHash(lineText)}`;
}

export function formatHashLine(lineNumber: number, lineText: string): string {
  return `${lineNumber}#${computeLineHash(lineText)}|${lineText}`;
}

export interface ParsedAnchor {
  readonly line: number;
  readonly hash: string;
}

export function parseAnchor(anchor: string): ParsedAnchor | null {
  if (!FAST_TOOLS_ANCHOR_PATTERN.test(anchor)) {
    return null;
  }
  const sep = anchor.indexOf("#");
  const line = Number.parseInt(anchor.slice(0, sep), 10);
  const hash = anchor.slice(sep + 1);
  if (!Number.isSafeInteger(line) || line < 0) {
    return null;
  }
  return { line, hash };
}

export interface SplitFileText {
  readonly bom: boolean;
  readonly eol: "\r\n" | "\n";
  readonly trailingNewline: boolean;
  readonly lines: string[];
}

export function splitFileText(raw: string): SplitFileText {
  const bom = raw.startsWith("\uFEFF");
  const body = bom ? raw.slice(1) : raw;
  if (body.length === 0) {
    return { bom, eol: "\n", trailingNewline: false, lines: [] };
  }
  const crlfIndex = body.indexOf("\r\n");
  const lfIndex = body.indexOf("\n");
  const eol: "\r\n" | "\n" = crlfIndex >= 0 && (lfIndex < 0 || crlfIndex < lfIndex) ? "\r\n" : "\n";
  const trailingNewline = body.endsWith("\n");
  const trimmed = trailingNewline
    ? body.endsWith("\r\n")
      ? body.slice(0, -2)
      : body.slice(0, -1)
    : body;
  const lines = trimmed.split(/\r?\n/);
  return { bom, eol, trailingNewline, lines };
}

export function joinFileText(parts: SplitFileText): string {
  const prefix = parts.bom ? "\uFEFF" : "";
  if (parts.lines.length === 0) {
    return prefix;
  }
  const body = parts.lines.join(parts.eol);
  return `${prefix}${body}${parts.trailingNewline ? parts.eol : ""}`;
}

export function isLikelyBinaryBytes(bytes: Uint8Array): boolean {
  const limit = Math.min(bytes.length, 8_192);
  for (let index = 0; index < limit; index += 1) {
    if (bytes[index] === 0) {
      return true;
    }
  }
  return false;
}
