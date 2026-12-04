// FILE: UsageRing.tsx
// Purpose: Shared usage-ring pieces: the tone colours and one track + arc pair. The app-rail
//          provider rings and the /usage report card draw their rings from these, so a given
//          tone reads the same everywhere.
// Layer: UI primitive

import { cn } from "~/lib/utils";

import type { RailUsageRingTone } from "./AppRailUsage.logic";

// Every ring uses the same scale, so its colour alone says how much is left.
export const USAGE_RING_TONE_CLASS_NAME: Record<
  RailUsageRingTone,
  { stroke: string; dot: string }
> = {
  healthy: { stroke: "stroke-emerald-500", dot: "bg-emerald-500" },
  fair: { stroke: "stroke-yellow-500", dot: "bg-yellow-500" },
  low: { stroke: "stroke-orange-500", dot: "bg-orange-500" },
  critical: { stroke: "stroke-red-500", dot: "bg-red-500" },
};

/**
 * One faint track plus, when `percent` is above zero, a rounded arc covering that share of
 * it. Render inside an `<svg>` rotated -90deg so the arc starts at twelve o'clock.
 */
export function UsageRingCircles({
  size,
  strokeWidth,
  radius,
  percent,
  strokeClassName,
}: {
  size: number;
  strokeWidth: number;
  radius: number;
  percent: number;
  strokeClassName?: string | undefined;
}) {
  return (
    <g>
      <circle
        cx={size / 2}
        cy={size / 2}
        r={radius}
        strokeWidth={strokeWidth}
        className="stroke-current opacity-15"
      />
      {percent > 0 ? (
        <circle
          cx={size / 2}
          cy={size / 2}
          r={radius}
          strokeWidth={strokeWidth}
          strokeLinecap="round"
          pathLength={100}
          strokeDasharray={`${percent} 100`}
          className={cn(
            "transition-[stroke-dasharray] duration-500 motion-reduce:transition-none",
            strokeClassName,
          )}
        />
      ) : null}
    </g>
  );
}
