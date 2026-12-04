import { describe, expect, it } from "vitest";

import { isPlainTextLineReport } from "./plainTextReport";

describe("isPlainTextLineReport", () => {
  it("accepts line-oriented command output", () => {
    expect(
      isPlainTextLineReport(
        [
          "Model: Opus 5.5",
          "Context: 78% (156k / 200k)",
          "Cost today: $4.12",
          "Session: 3h 12m",
        ].join("\n"),
      ),
    ).toBe(true);
  });

  it("leaves regular prose paragraphs to markdown", () => {
    expect(
      isPlainTextLineReport(
        "First paragraph of an answer.\n\nSecond paragraph.\n\nThird paragraph.\n\nFourth.",
      ),
    ).toBe(false);
  });

  it("leaves authored markdown to markdown", () => {
    expect(isPlainTextLineReport("Summary\n- one\n- two\n- three\n- four")).toBe(false);
    expect(isPlainTextLineReport("## Title\nline one\nline two\nline three")).toBe(false);
    expect(isPlainTextLineReport("a **bold** line\nline two\nline three\nline four")).toBe(false);
    expect(isPlainTextLineReport("```\ncode\n```\nafter\nmore")).toBe(false);
  });

  it("needs several short consecutive lines", () => {
    expect(isPlainTextLineReport("one\ntwo")).toBe(false);
    expect(isPlainTextLineReport(`${"x".repeat(200)}\ntwo\nthree\nfour`)).toBe(false);
  });
});
