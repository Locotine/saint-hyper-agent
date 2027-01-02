import { afterEach, beforeEach, expect, it, vi } from "vitest";

import { noteServerTime, serverNowIso, serverNowMs } from "./serverClock";

beforeEach(() => {
  vi.useFakeTimers();
  vi.setSystemTime("2027-01-01T13:42:50.000Z");
});
afterEach(() => {
  noteServerTime(new Date().toISOString());
  vi.useRealTimers();
});

it("follows the server when this device's clock is ahead or behind", () => {
  noteServerTime("2027-01-01T13:40:40.000Z");
  expect(serverNowIso()).toBe("2027-01-01T13:40:40.000Z");
  vi.advanceTimersByTime(5_000);
  expect(serverNowIso()).toBe("2027-01-01T13:40:45.000Z");
  noteServerTime("2027-01-01T13:50:00.000Z");
  expect(serverNowIso()).toBe("2027-01-01T13:50:00.000Z");
});

it("keeps its own clock for a short delay or a time it cannot read", () => {
  noteServerTime("2027-01-01T13:42:49.200Z");
  noteServerTime("soon");
  expect(serverNowMs()).toBe(Date.now());
});
