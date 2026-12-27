// FILE: TurnCostLabel.tsx
// Purpose: The small cost beside the time of an answer; its tooltip says what it is made of.
// Layer: Web chat presentation component
// Exports: TurnCostLabel

import { Tooltip, TooltipPopup, TooltipTrigger } from "../ui/tooltip";
import { describeTurnCost, type TurnCost } from "./turnCost.logic";

export function TurnCostLabel({ cost }: { cost: TurnCost }) {
  const described = describeTurnCost(cost);
  if (!described) return null;
  const label = <span className="tabular-nums">{described.label}</span>;
  if (described.parts.length === 0) return label;
  return (
    <Tooltip>
      <TooltipTrigger render={label} />
      <TooltipPopup side="top">
        <dl className="grid grid-cols-[auto_auto] gap-x-4 gap-y-0.5 tabular-nums">
          {described.parts.map((part) => (
            <div key={part.name} className="contents">
              <dt>{part.name}</dt>
              <dd className="text-right">{part.value}</dd>
            </div>
          ))}
        </dl>
        {described.estimated ? (
          <p className="mt-1 text-muted-foreground">
            Estimated: Claude only reports the whole turn.
          </p>
        ) : null}
      </TooltipPopup>
    </Tooltip>
  );
}
