import { describe, expect, it, vi } from "vitest";

vi.mock("react", () => ({
  useEffect: (effect: () => void) => effect(),
  useEffectEvent: (callback: unknown) => callback,
}));

import { usePinchZoom } from "./usePinchZoom";

describe("usePinchZoom", () => {
  it("scales with the size of a trackpad pinch and ignores a sideways one", () => {
    const element = new EventTarget();
    let zoom = 1;
    usePinchZoom(element as HTMLElement, {
      get zoom() {
        return zoom;
      },
      onZoom: (next) => {
        zoom = next;
      },
    });
    const wheel = (deltaY: number) => {
      const event = Object.assign(new Event("wheel", { cancelable: true }), {
        ctrlKey: true,
        deltaY,
      });
      element.dispatchEvent(event);
      return event;
    };

    wheel(-1);
    expect(zoom).toBeCloseTo(1.004, 3);
    wheel(-100);
    expect(zoom).toBeCloseTo(1.004 * Math.exp(0.4), 2);

    const before = zoom;
    expect(wheel(0).defaultPrevented).toBe(true);
    expect(zoom).toBe(before);
  });
});
