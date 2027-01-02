// FILE: longPressContextMenu.ts
// Purpose: Opens the app's right-click menus with a long press on iPhone and iPad. WebKit there
//          never sends `contextmenu` for a touch, unlike Android, so this sends it for every row,
//          tab and card that already has such a menu.
// Layer: Web touch support
// Exports: installLongPressContextMenu

/** Just before WebKit lifts a draggable row, which also ends the touch. */
const LONG_PRESS_MS = 450;
/** A finger that moves further scrolls or drags. */
const MOVE_TOLERANCE_PX = 10;
/** The system's own long press belongs here: link preview, text selection, caret. */
const NATIVE_LONG_PRESS_SELECTOR =
  'a[href], input, textarea, select, [contenteditable="true"], video, audio';

export function installLongPressContextMenu(): () => void {
  let press: { readonly x: number; readonly y: number; readonly timer: number } | null = null;
  // The press opened a menu, so the rest of this touch must not also click or drag the row.
  let opened = false;

  const cancelPress = () => {
    if (press) window.clearTimeout(press.timer);
    press = null;
  };
  const onTouchStart = (event: TouchEvent) => {
    cancelPress();
    opened = false;
    const touch = event.touches[0];
    const target = event.target;
    if (event.touches.length !== 1 || !touch || !(target instanceof Element)) return;
    if (target.closest(NATIVE_LONG_PRESS_SELECTOR)) return;
    const { clientX, clientY } = touch;
    const timer = window.setTimeout(() => {
      press = null;
      if (!target.isConnected) return;
      const menuEvent = new MouseEvent("contextmenu", {
        bubbles: true,
        cancelable: true,
        composed: true,
        button: 2,
        clientX,
        clientY,
      });
      // A handler that opens a menu cancels the browser's own.
      opened = !target.dispatchEvent(menuEvent);
    }, LONG_PRESS_MS);
    press = { x: clientX, y: clientY, timer };
  };
  const onTouchMove = (event: TouchEvent) => {
    const touch = event.touches[0];
    if (!press || !touch) return;
    if (Math.hypot(touch.clientX - press.x, touch.clientY - press.y) > MOVE_TOLERANCE_PX) {
      cancelPress();
    }
  };
  const onTouchEnd = (event: TouchEvent) => {
    cancelPress();
    if (opened && event.cancelable) event.preventDefault();
    if (event.touches.length === 0) opened = false;
  };
  const onDragStart = (event: DragEvent) => {
    if (!opened) return;
    event.preventDefault();
    event.stopPropagation();
  };

  const passive = { capture: true, passive: true } as const;
  const active = { capture: true, passive: false } as const;
  document.addEventListener("touchstart", onTouchStart, passive);
  document.addEventListener("touchmove", onTouchMove, passive);
  document.addEventListener("touchend", onTouchEnd, active);
  document.addEventListener("touchcancel", cancelPress, passive);
  document.addEventListener("dragstart", onDragStart, true);
  return () => {
    cancelPress();
    document.removeEventListener("touchstart", onTouchStart, passive);
    document.removeEventListener("touchmove", onTouchMove, passive);
    document.removeEventListener("touchend", onTouchEnd, active);
    document.removeEventListener("touchcancel", cancelPress, passive);
    document.removeEventListener("dragstart", onDragStart, true);
  };
}
