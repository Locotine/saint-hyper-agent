// FILE: RemoteFolderPickerDialog.tsx
// Purpose: Folder picker for remote SSH hosts (a host window, or Add project on a connected
//          host). Browses the host's folders through its server (`filesystem.browse`), marks
//          git repositories, and resolves `pickRemoteFolder()` with the chosen host path.
// Layer: Web UI dialog (mounted once in the root route)
// Exports: RemoteFolderPickerDialog

import type { FilesystemBrowseResult } from "@saint/contracts";
import { LOCAL_HOST_ID, type HostId } from "@saint/shared/hostId";
import { queryOptions, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef, useState } from "react";

import { apiFor } from "../hosts/hostScope";
import { useRemoteFolderPickerStore } from "../remoteFolderPickerStore";
import { ArrowUpIcon, EyeIcon, FolderIcon, GitBranchIcon, HomeIcon } from "~/lib/icons";
import { cn } from "~/lib/utils";
import { parentWorkspaceRoot } from "~/lib/workspaceDownload";
import { PROJECT_DIALOG_FIELD_CONTROL_CLASS_NAME } from "./CreateGitHubProjectFields";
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
import { InputGroup, InputGroupAddon, InputGroupInput } from "./ui/input-group";

const HOME_DIRECTORY = "~";
// Reopening the picker starts where the last pick on that host ended, like a native dialog.
const lastPickedDirectoryByHost = new Map<HostId, string>();

export function parentRemotePickerDirectory(directory: string): string | null {
  return parentWorkspaceRoot(directory);
}

export function remotePickerBrowsePath(directory: string): string {
  const trimmed = directory.trim();
  if (trimmed === HOME_DIRECTORY) return `${HOME_DIRECTORY}/`;
  if (trimmed.endsWith("/") || trimmed.endsWith("\\")) return trimmed;
  const usesBackslash = trimmed.includes("\\") || /^[A-Za-z]:$/u.test(trimmed);
  return usesBackslash ? `${trimmed}\\` : `${trimmed}/`;
}

function browseQueryOptions(hostId: HostId, directory: string) {
  return queryOptions<FilesystemBrowseResult>({
    queryKey: ["remote-folder-picker", hostId, directory],
    queryFn: async () => {
      const api = apiFor(hostId);
      if (!api) throw new Error("The host's server is unavailable.");
      return api.filesystem.browse({ partialPath: remotePickerBrowsePath(directory) });
    },
    // A host reconnect swaps the transport mid-request; the retry reads the new one.
    retry: (failureCount, error) => failureCount < 2 && error.message === "Transport disposed",
    staleTime: 5_000,
  });
}

export function RemoteFolderPickerDialog() {
  const resolve = useRemoteFolderPickerStore((state) => state.resolve);
  const settle = useRemoteFolderPickerStore((state) => state.settle);
  const hostId = useRemoteFolderPickerStore((state) => state.hostId);
  const hostName = useRemoteFolderPickerStore((state) => state.hostName);
  // Mounting per request resets navigation to the last picked folder.
  return resolve ? (
    <RemoteFolderPickerContent hostId={hostId} hostName={hostName} onSettle={settle} />
  ) : null;
}

function RemoteFolderPickerContent(props: {
  hostId: HostId;
  hostName: string | null;
  onSettle: (path: string | null) => void;
}) {
  const { hostId } = props;
  const [directory, setDirectory] = useState(
    () => lastPickedDirectoryByHost.get(hostId) ?? HOME_DIRECTORY,
  );
  const [draftPath, setDraftPath] = useState<string | null>(null);
  const [showHidden, setShowHidden] = useState(false);

  const queryClient = useQueryClient();
  const openRef = useRef(true);
  useEffect(() => {
    openRef.current = true;
    return () => {
      openRef.current = false;
    };
  }, []);

  const browseQuery = useQuery(browseQueryOptions(hostId, directory));

  const resolvedDirectory = browseQuery.data?.parentPath ?? null;
  const entries = (browseQuery.data?.entries ?? []).filter(
    (entry) => showHidden || !entry.name.startsWith("."),
  );
  const pathValue = draftPath ?? resolvedDirectory ?? directory;

  const navigate = (next: string) => {
    setDraftPath(null);
    setDirectory(next.trim() || HOME_DIRECTORY);
  };
  const typedPath = draftPath?.trim() ?? "";
  const choose = async () => {
    let chosen = resolvedDirectory;
    if (typedPath && typedPath !== resolvedDirectory) {
      // The list still shows the folder before the typed one. A path that cannot be read
      // keeps the dialog open with its error, as Enter does.
      navigate(typedPath);
      chosen = await queryClient.fetchQuery(browseQueryOptions(hostId, typedPath)).then(
        (listing) => listing.parentPath,
        () => null,
      );
    }
    if (!chosen || !openRef.current) return;
    lastPickedDirectoryByHost.set(hostId, chosen);
    props.onSettle(chosen);
  };

  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open) props.onSettle(null);
      }}
    >
      <DialogPopup className="max-w-xl">
        <DialogHeader className="px-5 pt-5">
          <DialogTitle>Choose a folder</DialogTitle>
          <DialogDescription>
            Folders on{" "}
            {props.hostName ?? (hostId === LOCAL_HOST_ID ? "the host machine" : "the server")}.
            Agents, git and terminals run there.
          </DialogDescription>
        </DialogHeader>
        <DialogPanel className="space-y-3 px-5" scrollFade={false}>
          <div className="mt-3 flex items-center gap-1.5">
            <InputGroup className={cn(PROJECT_DIALOG_FIELD_CONTROL_CLASS_NAME, "min-w-0 flex-1")}>
              <InputGroupAddon className="w-10 self-stretch border-e border-foreground/12 ps-0">
                <FolderIcon className="size-4 text-muted-foreground/70" aria-hidden="true" />
              </InputGroupAddon>
              <InputGroupInput
                value={pathValue}
                aria-label="Folder path on the remote host"
                spellCheck={false}
                autoCorrect="off"
                autoCapitalize="off"
                onChange={(event) => setDraftPath(event.target.value)}
                onKeyDown={(event) => {
                  if (event.key !== "Enter") return;
                  event.preventDefault();
                  navigate(pathValue);
                }}
              />
            </InputGroup>
            <Button
              variant="ghost"
              size="icon"
              aria-label="Parent folder"
              disabled={
                !resolvedDirectory || parentRemotePickerDirectory(resolvedDirectory) === null
              }
              onClick={() => {
                const parent = resolvedDirectory
                  ? parentRemotePickerDirectory(resolvedDirectory)
                  : null;
                if (parent) navigate(parent);
              }}
            >
              <ArrowUpIcon />
            </Button>
            <Button
              variant="ghost"
              size="icon"
              aria-label="Home folder"
              onClick={() => navigate(HOME_DIRECTORY)}
            >
              <HomeIcon />
            </Button>
            <Button
              variant="ghost"
              size="icon"
              aria-label={showHidden ? "Hide hidden folders" : "Show hidden folders"}
              aria-pressed={showHidden}
              className={cn(showHidden && "bg-foreground/8")}
              onClick={() => setShowHidden((current) => !current)}
            >
              <EyeIcon />
            </Button>
          </div>
          <div
            role="group"
            aria-label="Folders"
            className="h-72 overflow-y-auto rounded-lg border border-foreground/12 p-1"
          >
            {browseQuery.isError ? (
              <p className="px-2.5 py-2 text-ui-sm text-destructive">
                {browseQuery.error instanceof Error
                  ? browseQuery.error.message
                  : "Unable to read this folder."}
              </p>
            ) : browseQuery.isPending ? (
              <p className="px-2.5 py-2 text-ui-sm text-muted-foreground">Loading…</p>
            ) : entries.length === 0 ? (
              <p className="px-2.5 py-2 text-ui-sm text-muted-foreground">No folders here.</p>
            ) : (
              entries.map((entry) => (
                <button
                  key={entry.fullPath}
                  type="button"
                  className="flex w-full cursor-pointer items-center gap-2 rounded-md px-2.5 py-1.5 text-start text-ui outline-none hover:bg-foreground/6 focus-visible:bg-foreground/6"
                  onClick={() => navigate(entry.fullPath)}
                >
                  <FolderIcon
                    className="size-4 shrink-0 text-muted-foreground/70"
                    aria-hidden="true"
                  />
                  <span className="min-w-0 flex-1 truncate">{entry.name}</span>
                  {entry.isGitRepository ? (
                    <span className="flex shrink-0 items-center gap-1 text-ui-xs text-muted-foreground">
                      <GitBranchIcon className="size-3.5" aria-hidden="true" />
                      git
                    </span>
                  ) : null}
                </button>
              ))
            )}
          </div>
        </DialogPanel>
        <DialogFooter className="px-5 pb-5">
          <Button
            variant="ghost"
            shape="capsule"
            className="px-4 text-ui-lg sm:text-ui-lg"
            onClick={() => props.onSettle(null)}
          >
            Cancel
          </Button>
          <Button
            variant="prominent"
            className="px-4 text-ui-lg transition-opacity hover:scale-100 sm:text-ui-lg"
            disabled={!resolvedDirectory && !typedPath}
            onClick={() => void choose()}
          >
            Open
          </Button>
        </DialogFooter>
      </DialogPopup>
    </Dialog>
  );
}
