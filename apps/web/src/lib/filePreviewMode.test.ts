// FILE: filePreviewMode.test.ts
// Purpose: Unit tests for sticky Source/Preview resolution and storage helpers.
// Layer: Web unit tests

import * as Schema from "effect/Schema";
import { afterEach, describe, expect, it } from "vitest";

import { removeLocalStorageItem, setLocalStorageItem } from "~/hooks/useLocalStorage";
import {
  isMarkdownPreviewablePath,
  readStoredFilePreviewModes,
  resolveFilePreviewEnabled,
  resolvePreviewableFileKind,
  updateStoredFilePreviewMode,
  withFilePreviewMode,
} from "./filePreviewMode";

const TEST_STORAGE_KEY = "saint:test:file-preview-modes:v1";

afterEach(() => {
  removeLocalStorageItem(TEST_STORAGE_KEY);
});

describe("filePreviewMode", () => {
  it("detects previewable file kinds", () => {
    expect(isMarkdownPreviewablePath("README.md")).toBe(true);
    expect(isMarkdownPreviewablePath("docs/GUIDE.MDX")).toBe(true);
    expect(isMarkdownPreviewablePath("notes.markdown")).toBe(true);
    expect(isMarkdownPreviewablePath("src/index.ts")).toBe(false);

    expect(resolvePreviewableFileKind(null)).toBeNull();
    expect(resolvePreviewableFileKind("docs/guide.md")).toBe("markdown");
    expect(resolvePreviewableFileKind("out/report.HTML")).toBe("html");
    expect(resolvePreviewableFileKind("out/index.htm")).toBe("html");
    expect(resolvePreviewableFileKind("diagrams/arch.mmd")).toBe("mermaid");
    expect(resolvePreviewableFileKind("diagrams/arch.mermaid")).toBe("mermaid");
    expect(resolvePreviewableFileKind("src/app.ts")).toBeNull();
  });

  it("resolves defaults, sticky preferences, and controlled overrides per kind", () => {
    expect(
      resolveFilePreviewEnabled({
        kind: null,
        markdownPreviewDefault: true,
        controlledEnabled: true,
        preferredModes: { markdown: true },
      }),
    ).toBe(false);

    // Defaults when no sticky preference has been recorded yet.
    expect(resolveFilePreviewEnabled({ kind: "markdown", markdownPreviewDefault: false })).toBe(
      false,
    );
    expect(resolveFilePreviewEnabled({ kind: "markdown", markdownPreviewDefault: true })).toBe(
      true,
    );
    expect(resolveFilePreviewEnabled({ kind: "html", markdownPreviewDefault: false })).toBe(true);
    expect(resolveFilePreviewEnabled({ kind: "mermaid", markdownPreviewDefault: false })).toBe(
      true,
    );

    // Sticky preferences override defaults independently per kind.
    const modes = withFilePreviewMode({}, "markdown", true);
    expect(
      resolveFilePreviewEnabled({
        kind: "markdown",
        markdownPreviewDefault: false,
        preferredModes: modes,
      }),
    ).toBe(true);

    const markdownSourceOnly = withFilePreviewMode({}, "markdown", false);
    expect(
      resolveFilePreviewEnabled({
        kind: "markdown",
        markdownPreviewDefault: true,
        preferredModes: markdownSourceOnly,
      }),
    ).toBe(false);
    expect(
      resolveFilePreviewEnabled({
        kind: "html",
        markdownPreviewDefault: false,
        preferredModes: markdownSourceOnly,
      }),
    ).toBe(true);
    expect(
      resolveFilePreviewEnabled({
        kind: "mermaid",
        markdownPreviewDefault: false,
        preferredModes: markdownSourceOnly,
      }),
    ).toBe(true);

    // Explicit controlled override takes precedence.
    expect(
      resolveFilePreviewEnabled({
        kind: "markdown",
        markdownPreviewDefault: false,
        preferredModes: { markdown: false },
        controlledEnabled: true,
      }),
    ).toBe(true);
  });

  it("persists per-kind choices without clobbering other kinds and ignores corrupt storage", () => {
    expect(readStoredFilePreviewModes(TEST_STORAGE_KEY)).toEqual({});

    setLocalStorageItem(TEST_STORAGE_KEY, "not-an-object", Schema.String);
    expect(readStoredFilePreviewModes(TEST_STORAGE_KEY)).toEqual({});

    setLocalStorageItem(
      TEST_STORAGE_KEY,
      { markdown: "invalid" },
      Schema.Struct({ markdown: Schema.String }),
    );
    expect(readStoredFilePreviewModes(TEST_STORAGE_KEY)).toEqual({});

    removeLocalStorageItem(TEST_STORAGE_KEY);
    expect(updateStoredFilePreviewMode(TEST_STORAGE_KEY, "markdown", true)).toEqual({
      markdown: true,
    });
    expect(updateStoredFilePreviewMode(TEST_STORAGE_KEY, "mermaid", false)).toEqual({
      markdown: true,
      mermaid: false,
    });
    expect(readStoredFilePreviewModes(TEST_STORAGE_KEY)).toEqual({
      markdown: true,
      mermaid: false,
    });
  });
});
