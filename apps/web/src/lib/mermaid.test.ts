// FILE: mermaid.test.ts
// Purpose: Unit tests for Mermaid language/path detection, input guards, and
//          React Compiler compatibility of MermaidDiagram.
// Layer: Web unit tests

import { join } from "node:path";
import { isMermaidPreviewablePath } from "@saint/shared/localPreviewFiles";
import { describe, expect, it } from "vitest";

import { compileReactModule } from "../test/reactCompiler";
import { isMermaidLanguage, MAX_MERMAID_SOURCE_CHARS, renderMermaidSvg } from "./mermaid";

describe("Mermaid language and file extension helpers", () => {
  it("recognizes mermaid and mmd fence languages case-insensitively", () => {
    expect(isMermaidLanguage("mermaid")).toBe(true);
    expect(isMermaidLanguage("MERMAID")).toBe(true);
    expect(isMermaidLanguage("  mmd  ")).toBe(true);
    expect(isMermaidLanguage("typescript")).toBe(false);
    expect(isMermaidLanguage("markdown")).toBe(false);
    expect(isMermaidLanguage("")).toBe(false);
  });

  it("recognizes standalone .mmd and .mermaid paths on POSIX and Windows", () => {
    expect(isMermaidPreviewablePath("docs/architecture.mmd")).toBe(true);
    expect(isMermaidPreviewablePath("C:\\repo\\diagrams\\flow.MERMAID")).toBe(true);
    expect(isMermaidPreviewablePath("/srv/app/sequence.mmd")).toBe(true);
    expect(isMermaidPreviewablePath("foo.mmd/bar")).toBe(false);
    expect(isMermaidPreviewablePath("README.md")).toBe(false);
    expect(isMermaidPreviewablePath("diagram.mmd.bak")).toBe(false);
  });

  it("rejects empty, oversized, and pre-aborted render requests before loading Mermaid", async () => {
    await expect(renderMermaidSvg({ source: "   \n  ", theme: "light" })).rejects.toThrow(/empty/i);

    const oversized = `graph TD\n${"A --> B\n".repeat(Math.ceil(MAX_MERMAID_SOURCE_CHARS / 8) + 10)}`;
    await expect(renderMermaidSvg({ source: oversized, theme: "dark" })).rejects.toThrow(
      /character limit/i,
    );

    const controller = new AbortController();
    controller.abort();
    await expect(
      renderMermaidSvg({ source: "graph TD\nA --> B", theme: "light", signal: controller.signal }),
    ).rejects.toMatchObject({ name: "AbortError" });
  });
});

describe("MermaidDiagram React Compiler coverage", () => {
  it("compiles every function in MermaidDiagram.tsx without bailouts", () => {
    const events = compileReactModule(
      join(import.meta.dirname, "../components/MermaidDiagram.tsx"),
    );
    const errors = events
      .filter((event) => event.kind === "CompileError")
      .map(
        (event) =>
          `${event.fnName ?? "<anonymous>"}: ${event.detail?.reason ?? event.detail?.description ?? "unknown"}`,
      );
    expect(events.filter((event) => event.kind === "PipelineError")).toEqual([]);
    expect(errors).toEqual([]);
    expect(events.some((event) => event.kind === "CompileSuccess")).toBe(true);
  }, 60_000);
});
