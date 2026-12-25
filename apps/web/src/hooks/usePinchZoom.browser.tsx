import "../index.css";

import { page } from "vitest/browser";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import { MermaidDiagram } from "~/components/MermaidDiagram";
import { ExpandedImageOverlay } from "~/components/chat/ExpandedImageOverlay";
import { installPwaSafeAreaSync } from "~/lib/pwaSafeArea";
import { readPwaZoomScale, resetPwaZoomScale } from "~/lib/pwaZoom";

const IMAGE =
  "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='300' height='200'%3E%3Crect width='300' height='200' fill='teal'/%3E%3C/svg%3E";

let dispose = () => {};
beforeEach(() => {
  dispose = installPwaSafeAreaSync();
});
afterEach(() => {
  dispose();
  resetPwaZoomScale();
});

function touch(target: Element, type: string, points: ReadonlyArray<[number, number]>) {
  const touches = points.map(
    ([clientX, clientY], identifier) => new Touch({ identifier, target, clientX, clientY }),
  );
  const event = new TouchEvent(type, {
    bubbles: true,
    cancelable: true,
    touches,
    changedTouches: touches,
  });
  target.dispatchEvent(event);
  return event;
}

/** Spreads two fingers around (x, y) from 100px to `to` px apart. */
function pinch(target: Element, x: number, y: number, to: number) {
  touch(target, "touchstart", [
    [x - 50, y],
    [x + 50, y],
  ]);
  const move = touch(target, "touchmove", [
    [x - to / 2, y],
    [x + to / 2, y],
  ]);
  touch(target, "touchend", []);
  return move;
}

it("pinches the expanded image, not the app's text, and drags the zoomed image", async () => {
  await render(
    <ExpandedImageOverlay
      expandedImage={{ images: [{ src: IMAGE, name: "Diagram" }], index: 0 }}
      onClose={vi.fn()}
      onNavigate={vi.fn()}
    />,
  );
  const image = page.getByRole("img", { name: "Diagram" }).element() as HTMLImageElement;
  await vi.waitFor(() => expect(image.getBoundingClientRect().width).toBeGreaterThan(200));
  const before = image.getBoundingClientRect();
  // A quarter into the image: that point must stay under the fingers.
  const x = before.left + before.width / 4;
  const y = before.top + before.height / 2;

  expect(pinch(image, x, y, 200).defaultPrevented).toBe(true);

  await vi.waitFor(() =>
    expect(image.getBoundingClientRect().width).toBeCloseTo(before.width * 2, 0),
  );
  const zoomed = image.getBoundingClientRect();
  expect(zoomed.left + zoomed.width / 4).toBeCloseTo(x, 0);
  expect(readPwaZoomScale()).toBe(1);

  const pointer = (type: string, clientX: number) =>
    image.dispatchEvent(
      new PointerEvent(type, { bubbles: true, pointerId: 1, button: 0, clientX, clientY: y }),
    );
  image.setPointerCapture = () => {};
  pointer("pointerdown", x);
  pointer("pointermove", x - 40);
  pointer("pointerup", x - 40);
  await vi.waitFor(() =>
    expect(image.getBoundingClientRect().left).toBeCloseTo(zoomed.left - 40, 0),
  );

  // Pinching far in again returns to the fitted image, never below it.
  pinch(image, x, y, 10);
  await vi.waitFor(() => expect(image.getBoundingClientRect().left).toBeCloseTo(before.left, 0));
  expect(image.getBoundingClientRect().width).toBeCloseTo(before.width, 0);
});

it("pinches a Mermaid diagram alone, inline and in fullscreen", async () => {
  await render(
    <div style={{ width: 360 }}>
      <MermaidDiagram
        variant="block"
        code={"flowchart LR\n  A[One step]-->B[Two steps]-->C[Three steps]-->D[Four steps]"}
      />
      <p>Text behind</p>
    </div>,
  );
  const diagram = () => document.querySelector(".mermaid-diagram__canvas > svg")!;
  await vi.waitFor(() => expect(diagram()).not.toBeNull(), { timeout: 15_000 });
  const before = diagram().getBoundingClientRect();
  const x = before.left + (before.width * 3) / 4;
  const y = before.top + before.height / 2;

  pinch(diagram(), x, y, 200);

  await expect.element(page.getByText("200%")).toBeVisible();
  const zoomed = diagram().getBoundingClientRect();
  expect(zoomed.width).toBeCloseTo(before.width * 2, 0);
  expect(Math.abs(zoomed.left + (zoomed.width * 3) / 4 - x)).toBeLessThan(20);
  expect(readPwaZoomScale()).toBe(1);

  // The text around it still zooms the app.
  pinch(page.getByText("Text behind").element(), 100, 100, 130);
  await vi.waitFor(() => expect(readPwaZoomScale()).toBeCloseTo(1.3, 2));
  resetPwaZoomScale();

  await page.getByRole("button", { name: "Fullscreen diagram" }).click();
  const fullscreen = () =>
    document.querySelector('[role="dialog"] .mermaid-diagram__canvas > svg')!;
  await vi.waitFor(() => expect(fullscreen()).not.toBeNull());
  const rect = fullscreen().getBoundingClientRect();
  pinch(fullscreen(), rect.left + 60, rect.top + 20, 150);
  await vi.waitFor(() =>
    expect(document.querySelector('[role="dialog"]')?.textContent).toContain("300%"),
  );
  expect(readPwaZoomScale()).toBe(1);
});
