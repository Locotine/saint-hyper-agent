// FILE: ClaudeLoginExpiredDivider.tsx
// Purpose: Tell that the Claude login of this chat expired, and sign in again from here.
// Layer: Chat transcript UI
// Why: No retry can work before a new login, so this replaces the failure banner. A finished
//      login continues the stopped task.

import type { ThreadId } from "@saint/contracts";
import { LOCAL_HOST_ID } from "@saint/shared/hostId";
import { useQueryClient } from "@tanstack/react-query";
import { lazy, memo, Suspense, useState } from "react";

import {
  getProviderInstanceOptions,
  useAppSettings,
  type ProviderInstanceOption,
} from "~/appSettings";
import { useHostHandle } from "~/hosts/hostScope";
import { PlayIcon } from "~/lib/icons";
import { resolveProviderInstancesForHost } from "~/lib/providerAvailability";
import { serverConfigQueryOptions } from "~/lib/serverReactQuery";
import { getThreadFromState } from "../../threadDerivation";
import { ProviderIcon } from "../ProviderIcon";
import { Button } from "../ui/button";

const ProviderSignInDialog = lazy(() => import("../settings/ProviderSignInDialog"));

const LOGIN_COMMAND = "claude auth login";

export const ClaudeLoginExpiredDivider = memo(function ClaudeLoginExpiredDivider({
  threadId,
  onContinue,
  continueDisabled = false,
}: {
  readonly threadId: ThreadId | null;
  /** Absent on a failure the chat already moved past; the row then only reports it. */
  readonly onContinue?: (() => void) | undefined;
  readonly continueDisabled?: boolean;
}) {
  const { settings } = useAppSettings();
  const chatHost = useHostHandle();
  const queryClient = useQueryClient();
  const [signInAccount, setSignInAccount] = useState<ProviderInstanceOption | null>(null);

  const startLogin = () => {
    const thread = threadId ? getThreadFromState(chatHost.store.getState(), threadId) : undefined;
    // The accounts of the chat's machine: a host reports its own.
    const accounts = resolveProviderInstancesForHost({
      hostId: chatHost.hostId,
      localProviderInstances: getProviderInstanceOptions(settings),
      providerStatuses:
        chatHost.hostId === LOCAL_HOST_ID
          ? []
          : (queryClient.getQueryData(serverConfigQueryOptions(chatHost.hostId).queryKey)
              ?.providers ?? []),
    }).filter((account) => account.provider === "claudeAgent");
    const accountById = (instanceId: string | null | undefined) =>
      accounts.find((account) => account.instanceId === instanceId);
    setSignInAccount(
      accountById(thread?.session?.providerInstanceId) ??
        accountById(thread?.modelSelection.instanceId) ??
        accountById("claudeAgent") ??
        null,
    );
  };

  return (
    <div
      data-claude-login-expired="true"
      className="flex w-full items-center gap-4 py-3 font-system-ui"
    >
      <span aria-hidden className="h-px min-w-0 flex-1 bg-[color:var(--color-border-light)]" />
      <span className="inline-flex min-w-0 shrink flex-wrap items-center justify-center gap-2 text-ui-sm text-muted-foreground">
        <span className="inline-flex items-center gap-2">
          <ProviderIcon provider="claudeAgent" className="size-3.5 shrink-0" />
          Claude login expired
        </span>
        {onContinue ? (
          <span className="inline-flex items-center gap-2.5 rounded-full border border-[color:var(--color-border)] bg-[var(--color-background-elevated-secondary)] py-0.5 pr-0.5 pl-3">
            <code className="font-mono text-ui-sm text-foreground">{LOGIN_COMMAND}</code>
            <Button
              size="xs"
              shape="capsule"
              aria-label={`Run ${LOGIN_COMMAND}`}
              disabled={continueDisabled || signInAccount !== null}
              onClick={startLogin}
            >
              <PlayIcon className="size-3" />
              Run
            </Button>
          </span>
        ) : null}
      </span>
      <span aria-hidden className="h-px min-w-0 flex-1 bg-[color:var(--color-border-light)]" />
      {signInAccount ? (
        <Suspense fallback={null}>
          <ProviderSignInDialog
            provider="claudeAgent"
            instanceId={String(signInAccount.instanceId)}
            accountLabel={signInAccount.label}
            savedLoginExpired
            onClose={(signedIn) => {
              setSignInAccount(null);
              if (signedIn && !continueDisabled) onContinue?.();
            }}
          />
        </Suspense>
      ) : null}
    </div>
  );
});
