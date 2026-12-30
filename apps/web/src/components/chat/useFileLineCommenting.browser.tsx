// FILE: useFileLineCommenting.browser.tsx
// Purpose: Browser regressions for file-line comment state resets.
// Layer: Browser UI test

import { useState } from "react";
import { page } from "vitest/browser";
import { afterEach, describe, expect, it } from "vitest";
import { render } from "vitest-browser-react";

import { useFileLineCommenting, type FileLineGeometry } from "./useFileLineCommenting";

const LINE: FileLineGeometry = {
  lineNumber: 7,
  top: 10,
  height: 20,
  left: 30,
  containerWidth: 400,
};

function CommentingHarness() {
  const [enabled, setEnabled] = useState(true);
  const [resetKey, setResetKey] = useState("a.ts");
  const commenting = useFileLineCommenting({ enabled, resetKey });

  return (
    <>
      <button type="button" onClick={() => commenting.openComment(LINE)}>
        Open comment
      </button>
      <button type="button" onClick={() => setEnabled((current) => !current)}>
        Toggle source
      </button>
      <button type="button" onClick={() => setResetKey("b.ts")}>
        Open B
      </button>
      <button type="button" onClick={() => setResetKey("a.ts")}>
        Open A
      </button>
      <div
        onMouseMove={commenting.onContainerMouseMove}
        onMouseLeave={commenting.onContainerMouseLeave}
      >
        <span className="line">Source line</span>
        <pre className="editor-file-viewer__plain" style={{ lineHeight: "20px", margin: 0 }}>
          <code data-line-numbers={"1\n2\n3\n4"} style={{ display: "block" }}>
            {"one\ntwo\nthree\n"}
          </code>
        </pre>
      </div>
      <output aria-label="Active comment">
        {commenting.activeLine ? `${resetKey}:${commenting.activeLine.lineNumber}` : "none"}
      </output>
      <output aria-label="Hovered line">
        {commenting.hoveredLine ? `${resetKey}:${commenting.hoveredLine.lineNumber}` : "none"}
      </output>
    </>
  );
}

describe("useFileLineCommenting", () => {
  afterEach(() => {
    document.body.innerHTML = "";
  });

  it("clears an active comment across Source→Markdown→Source", async () => {
    await render(<CommentingHarness />);

    await page.getByRole("button", { name: "Open comment" }).click();
    await expect.element(page.getByLabelText("Active comment")).toHaveTextContent("a.ts:7");

    await page.getByRole("button", { name: "Toggle source" }).click();
    await expect.element(page.getByLabelText("Active comment")).toHaveTextContent("none");
    await page.getByRole("button", { name: "Toggle source" }).click();

    await expect.element(page.getByLabelText("Active comment")).toHaveTextContent("none");
  });

  it("clears an active comment across A→B→A", async () => {
    await render(<CommentingHarness />);

    await page.getByRole("button", { name: "Open comment" }).click();
    await expect.element(page.getByLabelText("Active comment")).toHaveTextContent("a.ts:7");

    await page.getByRole("button", { name: "Open B" }).click();
    await expect.element(page.getByLabelText("Active comment")).toHaveTextContent("none");
    await page.getByRole("button", { name: "Open A" }).click();

    await expect.element(page.getByLabelText("Active comment")).toHaveTextContent("none");
  });

  it("tells the lines of a long file, which is one text, by the height of the pointer", async () => {
    await render(<CommentingHarness />);
    const code = page.getByText("three");
    const hovered = page.getByLabelText("Hovered line");

    await code.hover({ position: { x: 5, y: 50 } });
    await expect.element(hovered).toHaveTextContent("a.ts:3");
    await code.hover({ position: { x: 5, y: 25 } });
    await expect.element(hovered).toHaveTextContent("a.ts:2");
    await code.hover({ position: { x: 5, y: 2 } });
    await expect.element(hovered).toHaveTextContent("a.ts:1");
  });

  it("clears a hovered line across disable and re-enable", async () => {
    await render(<CommentingHarness />);

    await page.getByText("Source line").hover();
    await expect.element(page.getByLabelText("Hovered line")).toHaveTextContent("a.ts:1");

    await page.getByRole("button", { name: "Toggle source" }).click();
    await page.getByRole("button", { name: "Toggle source" }).click();

    await expect.element(page.getByLabelText("Hovered line")).toHaveTextContent("none");
  });
});
