// FILE: RefreshProviderModelsButton.tsx
// Purpose: Ask every enabled account of a provider for its models again.
// Layer: Settings UI

import type { ProviderKind } from "@saint/contracts";
import { pluralize } from "@saint/shared/text";
import { useQueryClient } from "@tanstack/react-query";
import { useState } from "react";

import type { AppSettings, ProviderInstanceOption } from "~/appSettings";
import { refreshProviderInstanceModels } from "~/hooks/useProviderModelCatalog";
import { useHostId } from "~/hosts/hostScope";
import { RefreshCwIcon } from "~/lib/icons";
import { cn } from "~/lib/utils";
import { Button } from "../ui/button";
import { toastManager } from "../ui/toast";

export function RefreshProviderModelsButton(props: {
  provider: ProviderKind;
  accounts: ReadonlyArray<ProviderInstanceOption>;
  settings: AppSettings;
}) {
  const queryClient = useQueryClient();
  const hostId = useHostId();
  const [pending, setPending] = useState(false);
  const accounts = props.accounts.filter((account) => account.enabled);

  const refreshAll = async () => {
    setPending(true);
    const results = await Promise.allSettled(
      accounts.map((account) =>
        refreshProviderInstanceModels({
          queryClient,
          settings: props.settings,
          provider: props.provider,
          instanceId: account.instanceId,
          cwd: null,
          hostId,
          refresh: "now",
        }),
      ),
    );
    setPending(false);
    const failed = accounts.filter((_, index) => results[index]?.status === "rejected");
    toastManager.add(
      failed.length === 0
        ? {
            type: "success",
            title: "Models updated",
            description: `Checked ${accounts.length} ${pluralize(accounts.length, "account")} for new models.`,
          }
        : {
            type: "error",
            title: "Couldn’t update models",
            description: failed.map((account) => account.label).join(", "),
          },
    );
  };

  return (
    <Button
      type="button"
      size="xs"
      variant="outline"
      disabled={pending || accounts.length === 0}
      title="Check every enabled account for new models"
      onClick={() => void refreshAll()}
    >
      <RefreshCwIcon
        aria-hidden
        className={cn("size-3.5", pending && "motion-safe:animate-spin")}
      />
      Refresh models
    </Button>
  );
}
