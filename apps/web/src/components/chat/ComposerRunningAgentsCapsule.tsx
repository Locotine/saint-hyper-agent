// FILE: ComposerRunningAgentsCapsule.tsx
// Purpose: Compact "N agents running" capsule above the composer while any of the
// thread's subagents is still at work, during the turn and after it settles. A
// click brings the newest running agent's transcript card into view, or opens the
// agent's own chat when no card stands for it.
// Layer: Chat composer UI
// Exports: ComposerRunningAgentsCapsule

import { pluralize } from "@saint/shared/text";

import { BotIcon } from "~/lib/icons";
import { ComposerCapsule } from "./ComposerCapsule";
import { COMPOSER_STACKED_PANEL_ICON_CLASS_NAME } from "./composerStackedPanelStyles";

interface ComposerRunningAgentsCapsuleProps {
  count: number;
  /** Shows the running agent; omitted when neither a transcript row nor a chat stands for it. */
  onShow?: (() => void) | undefined;
}

export function ComposerRunningAgentsCapsule({ count, onShow }: ComposerRunningAgentsCapsuleProps) {
  return (
    <ComposerCapsule
      icon={<BotIcon className={COMPOSER_STACKED_PANEL_ICON_CLASS_NAME} />}
      onClick={onShow}
      testId="running-agents-capsule"
    >
      {count} {pluralize(count, "agent")} running
    </ComposerCapsule>
  );
}
