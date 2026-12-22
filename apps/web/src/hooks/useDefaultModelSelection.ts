import type { ModelSelection } from "@saint/contracts";
import { useMemo } from "react";

import { useAppSettings } from "~/appSettings";
import { resolveDefaultModelSelection } from "~/composerDraftModels";

/** The model chosen in Settings for new work; null when none is. */
export function useDefaultModelSelection(): ModelSelection | null {
  const { defaultProvider, defaultModel, defaultEffort } = useAppSettings().settings;
  return useMemo(
    () => resolveDefaultModelSelection({ defaultProvider, defaultModel, defaultEffort }),
    [defaultEffort, defaultModel, defaultProvider],
  );
}
