import { describe, expect, it } from "vitest";
import { Schema } from "effect";

import {
  FAST_TOOLS_ANCHOR_PATTERN,
  FastToolsPatchLinesRequest,
  FastToolsPatchStructuredRequest,
  FastToolsReadRequest,
  FastToolsReplaceInFilesRequest,
  FastToolsSearchRequest,
} from "./fastTools";

describe("fastTools contracts", () => {
  it("accepts valid anchors including 0#00 prepend sentinel", () => {
    expect(FAST_TOOLS_ANCHOR_PATTERN.test("0#00")).toBe(true);
    expect(FAST_TOOLS_ANCHOR_PATTERN.test("1#a3")).toBe(true);
    expect(FAST_TOOLS_ANCHOR_PATTERN.test("142#z9")).toBe(true);
    expect(FAST_TOOLS_ANCHOR_PATTERN.test("0#ab")).toBe(false);
    expect(FAST_TOOLS_ANCHOR_PATTERN.test("1#A3")).toBe(false);
    expect(FAST_TOOLS_ANCHOR_PATTERN.test("1#a")).toBe(false);
    expect(FAST_TOOLS_ANCHOR_PATTERN.test("-1#a3")).toBe(false);
  });

  it("decodes valid read, search, patch, replace, and structured requests", () => {
    const read = Schema.decodeUnknownSync(FastToolsReadRequest)({
      cwd: "/repo",
      path: "src/app.ts",
      mode: "lines",
      start: 1,
      end: 50,
    });
    expect(read.mode).toBe("lines");

    const search = Schema.decodeUnknownSync(FastToolsSearchRequest)({
      cwd: "/repo",
      query: "createServer",
      context: 2,
      limit: 25,
    });
    expect(search.limit).toBe(25);

    const patch = Schema.decodeUnknownSync(FastToolsPatchLinesRequest)({
      cwd: "/repo",
      path: "src/app.ts",
      edits: [
        { start: "10#a1", end: "12#b2", content: "const x = 1;" },
        { after: "0#00", content: "// header" },
      ],
    });
    expect(patch.edits).toHaveLength(2);

    const replace = Schema.decodeUnknownSync(FastToolsReplaceInFilesRequest)({
      cwd: "/repo",
      pattern: "oldName",
      replacement: "newName",
      maxFiles: 10,
      dryRun: true,
    });
    expect(replace.maxFiles).toBe(10);

    const structured = Schema.decodeUnknownSync(FastToolsPatchStructuredRequest)({
      cwd: "/repo",
      path: "package.json",
      ops: [{ op: "set", pointer: "/scripts/lint", value: "oxlint" }],
    });
    expect(structured.ops).toHaveLength(1);
  });

  it("rejects out-of-bounds limits and empty edits", () => {
    expect(() =>
      Schema.decodeUnknownSync(FastToolsSearchRequest)({
        cwd: "/repo",
        query: "x",
        limit: 500,
      }),
    ).toThrow();
    expect(() =>
      Schema.decodeUnknownSync(FastToolsPatchLinesRequest)({
        cwd: "/repo",
        path: "src/app.ts",
        edits: [],
      }),
    ).toThrow();
    expect(() =>
      Schema.decodeUnknownSync(FastToolsReplaceInFilesRequest)({
        cwd: "/repo",
        pattern: "a",
        replacement: "b",
        maxFiles: 0,
      }),
    ).toThrow();
  });
});
