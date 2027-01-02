import { afterEach, beforeEach, expect, it, vi } from "vitest";

import { installLongPressContextMenu } from "./longPressContextMenu";

let uninstall = () => {};
let row: HTMLElement;
const onMenu = vi.fn((event: MouseEvent) => event.preventDefault());

function touch(type: string, x = 20, y = 30, target: Element = row): TouchEvent {
  const point = new Touch({ identifier: 1, target, clientX: x, clientY: y });
  const event = new TouchEvent(type, {
    bubbles: true,
    cancelable: true,
    touches: type === "touchend" ? [] : [point],
    changedTouches: [point],
  });
  target.dispatchEvent(event);
  return event;
}

beforeEach(() => {
  vi.useFakeTimers();
  onMenu.mockClear();
  document.body.innerHTML =
    '<button id="row">Chat</button><a id="link" href="https://example.com/">Link</a>';
  row = document.getElementById("row")!;
  document.body.addEventListener("contextmenu", onMenu);
  uninstall = installLongPressContextMenu();
});
afterEach(() => {
  uninstall();
  document.body.removeEventListener("contextmenu", onMenu);
  document.body.innerHTML = "";
  vi.useRealTimers();
});

it("opens the row's menu where the finger is and does not click or drag the row after", () => {
  touch("touchstart");
  vi.advanceTimersByTime(500);
  expect(onMenu).toHaveBeenCalledOnce();
  expect(onMenu.mock.calls[0]![0]).toMatchObject({ clientX: 20, clientY: 30 });
  const drag = new DragEvent("dragstart", { bubbles: true, cancelable: true });
  row.dispatchEvent(drag);
  expect(drag.defaultPrevented).toBe(true);
  expect(touch("touchend").defaultPrevented).toBe(true);
});

it("leaves taps, scrolling and places without a menu alone", () => {
  touch("touchstart");
  vi.advanceTimersByTime(200);
  expect(touch("touchend").defaultPrevented).toBe(false);
  vi.advanceTimersByTime(500);

  touch("touchstart");
  touch("touchmove", 20, 60);
  vi.advanceTimersByTime(500);
  expect(onMenu).not.toHaveBeenCalled();

  document.body.removeEventListener("contextmenu", onMenu);
  touch("touchstart");
  vi.advanceTimersByTime(500);
  expect(touch("touchend").defaultPrevented).toBe(false);
});

it("leaves links to the system's own long press", () => {
  touch("touchstart", 20, 30, document.getElementById("link")!);
  vi.advanceTimersByTime(500);
  expect(onMenu).not.toHaveBeenCalled();
});
