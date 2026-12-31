const DAY = 24 * 60 * 60 * 1000;

export const systemClock = { now: () => Date.now() };

/** A clock for tests that only moves when told to. */
export function manualClock(start = Date.UTC(2026, 0, 1)) {
  let time = start;
  return {
    now: () => time,
    advanceDays(days) {
      time += days * DAY;
    },
  };
}

export const daysBetween = (from, to) => Math.floor((to - from) / DAY);

export const isoDay = (time) => new Date(time).toISOString().slice(0, 10);

export const isoMonth = (time) => isoDay(time).slice(0, 7);
