// FILE: RemoteSshPassphraseDialog.tsx
// Purpose: Global popup dialog prompting for an SSH private key passphrase when
//          connecting to a Remote SSH host, with an optional "Remember passphrase" toggle.
// Layer: Web UI Dialog

import { useEffect, useState, type FormEvent } from "react";
import { useRemoteSshState } from "../hooks/useRemoteSshState";
import { remoteSshBridge } from "../lib/devLoopbackHosts";
import { Button } from "./ui/button";
import { Checkbox } from "./ui/checkbox";
import {
  Dialog,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogPanel,
  DialogPopup,
  DialogTitle,
} from "./ui/dialog";
import { Input } from "./ui/input";

export function RemoteSshPassphraseDialog() {
  const remoteSshState = useRemoteSshState();
  const prompt = remoteSshState?.pendingPassphrasePrompt ?? null;
  const [passphrase, setPassphrase] = useState("");
  const [remember, setRemember] = useState(true);
  const [submitting, setSubmitting] = useState(false);

  const requestId = prompt?.requestId ?? null;

  useEffect(() => {
    setPassphrase("");
    setSubmitting(false);
  }, [requestId]);

  if (!prompt) {
    return null;
  }

  const handleCancel = async () => {
    if (submitting) return;
    setSubmitting(true);
    try {
      await remoteSshBridge()?.submitPassphrase?.({
        requestId: prompt.requestId,
        passphrase: null,
        remember: false,
        canceled: true,
      });
    } finally {
      setSubmitting(false);
    }
  };

  const handleSubmit = async (event: FormEvent) => {
    event.preventDefault();
    if (submitting) return;
    setSubmitting(true);
    try {
      await remoteSshBridge()?.submitPassphrase?.({
        requestId: prompt.requestId,
        passphrase,
        remember,
        canceled: false,
      });
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open) {
          void handleCancel();
        }
      }}
    >
      <DialogPopup className="max-w-md" showCloseButton={false}>
        <form onSubmit={(e) => void handleSubmit(e)}>
          <DialogHeader>
            <DialogTitle>SSH Key Passphrase</DialogTitle>
            <DialogDescription className="text-ui-sm">
              {prompt.host}: {prompt.prompt}
            </DialogDescription>
          </DialogHeader>
          <DialogPanel className="flex flex-col gap-3">
            {prompt.error ? (
              <p className="text-ui-sm text-destructive" role="alert">
                {prompt.error}
              </p>
            ) : null}
            <Input
              aria-label="SSH key passphrase"
              autoFocus
              disabled={submitting}
              onChange={(event) => setPassphrase(event.target.value)}
              placeholder="Enter passphrase"
              type="password"
              value={passphrase}
            />
            <label className="flex cursor-pointer items-center gap-2 text-ui-sm text-muted-foreground select-none">
              <Checkbox
                checked={remember}
                disabled={submitting}
                onCheckedChange={(checked) => setRemember(checked === true)}
              />
              <span>Remember passphrase for this host</span>
            </label>
          </DialogPanel>
          <DialogFooter>
            <Button
              disabled={submitting}
              onClick={() => void handleCancel()}
              type="button"
              variant="outline"
            >
              Cancel
            </Button>
            <Button disabled={submitting} type="submit">
              {submitting ? "Unlocking..." : "Unlock"}
            </Button>
          </DialogFooter>
        </form>
      </DialogPopup>
    </Dialog>
  );
}
