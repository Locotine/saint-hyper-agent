// FILE: ProjectRunDialog.tsx
// Purpose: The sidebar's "Start dev" dialog, for this computer's projects and a remote host's.
// Layer: Sidebar UI
// Exports: ProjectRunDialog

import type { useSidebarProjectRunController } from "~/hooks/useSidebarProjectRunController";
import { PlayIcon } from "~/lib/icons";
import { Button } from "./ui/button";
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

export function ProjectRunDialog(props: {
  controller: ReturnType<typeof useSidebarProjectRunController>;
}) {
  const {
    projectRunDialogProjectId,
    projectRunDialogProject,
    projectRunDialogExistingRun,
    projectRunDialogCommandDraft,
    setProjectRunDialogCommandDraft,
    projectRunDialogCommandIsValid,
    projectRunDialogCommandIsPending,
    closeProjectRunDialog,
    handleConfirmProjectRun,
  } = props.controller;
  return (
    <Dialog
      open={projectRunDialogProjectId !== null}
      onOpenChange={(open) => {
        if (!open) {
          closeProjectRunDialog();
        }
      }}
    >
      <DialogPopup className="max-w-md">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2 text-base">
            <PlayIcon className="size-4 text-emerald-500" />
            Start dev
          </DialogTitle>
          <DialogDescription>
            {projectRunDialogProject ? projectRunDialogProject.name : "Project"}
          </DialogDescription>
        </DialogHeader>
        <DialogPanel className="space-y-2">
          <label
            htmlFor="project-run-command-input"
            className="block text-ui-xs font-medium text-[var(--color-text-foreground-secondary)]"
          >
            Command
          </label>
          <Input
            id="project-run-command-input"
            autoFocus
            spellCheck={false}
            autoComplete="off"
            autoCapitalize="off"
            autoCorrect="off"
            placeholder="e.g. npm run dev"
            value={projectRunDialogCommandDraft}
            aria-invalid={
              projectRunDialogCommandIsValid || projectRunDialogCommandIsPending ? undefined : true
            }
            onChange={(event) => setProjectRunDialogCommandDraft(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Enter") {
                event.preventDefault();
                handleConfirmProjectRun();
              }
            }}
          />
          {projectRunDialogCommandIsValid || projectRunDialogCommandIsPending ? null : (
            <p className="text-ui-sm text-destructive">Enter a command to run.</p>
          )}
        </DialogPanel>
        <DialogFooter>
          <Button variant="outline" onClick={closeProjectRunDialog}>
            Cancel
          </Button>
          <Button
            onClick={handleConfirmProjectRun}
            disabled={!projectRunDialogCommandIsValid || Boolean(projectRunDialogExistingRun)}
          >
            <PlayIcon className="size-4" />
            Run
          </Button>
        </DialogFooter>
      </DialogPopup>
    </Dialog>
  );
}
