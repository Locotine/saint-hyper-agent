// FILE: OfficeFilePreview.tsx
// Purpose: Shows Word, Excel and PowerPoint files from this computer or a remote host. The file is
//          downloaded once, then checked and drawn in workers, so a large document never blocks the
//          app. Adapted from an MIT-licensed project; see NOTICE.
// Layer: Web file-preview component
// Exports: OfficeFilePreview

import type { OfficePreviewKind } from "@saint/shared/localPreviewFiles";
import { lazy, Suspense, useEffect, useState } from "react";

import { useHostId } from "~/hosts/hostScope";
import { useStableCallback } from "~/hooks/useStableCallback";
import { TriangleAlertIcon } from "~/lib/icons";
import { buildLocalImageUrlOrNull } from "~/lib/localImageUrls";
import { useHostExplicitUrl } from "../LocalImagePreview";
import { Button } from "../ui/button";
import {
  FILE_SURFACE_SUBHEADER_CLASS,
  FileSurfaceLoading,
  FileSurfaceNotice,
} from "./officeChrome";
import {
  OFFICE_PREVIEW_MAX_BYTES,
  type OfficeWorkerResult,
  type PreparedOfficeFile,
} from "./officePreviewProtocol";
import { isPreviewError } from "./previewFailure";
import { previewErrorText, previewFailureText } from "./previewFailureMessages";
import { readBoundedDocument } from "./readBoundedDocument";

const WordDocument = lazy(() => import("./WordDocument"));
const Spreadsheet = lazy(() => import("./Spreadsheet"));
const Presentation = lazy(() => import("./Presentation"));

const PREPARE_TIMEOUT_MS = 30_000;

type Failure = { readonly message: string; readonly tooLarge: boolean };

export function OfficeFilePreview(props: {
  kind: OfficePreviewKind;
  /** Workspace-relative path (resolved server-side against cwd) or an allowed absolute path. */
  filePath: string;
  cwd: string | null | undefined;
  previewGrant?: string | null | undefined;
  cacheKey?: string | number | undefined;
  onPreviewReady?: (() => void) | undefined;
  onPreviewError?: (() => void) | undefined;
}) {
  const hostId = useHostId();
  // Rebuilds the address when a remote host's tunnel moves.
  void useHostExplicitUrl(hostId);
  const src = buildLocalImageUrlOrNull({
    src: props.filePath,
    cwd: props.cwd ?? undefined,
    grant: props.previewGrant,
    cacheKey: props.cacheKey,
    hostId,
  });
  const [allowLarge, setAllowLarge] = useState(false);
  if (src === null) {
    return <OfficeFailure failure={{ message: "This host is not connected.", tooLarge: false }} />;
  }
  return (
    <OfficeDocument
      key={`${src}\0${allowLarge}`}
      src={src}
      kind={props.kind}
      limit={allowLarge ? Infinity : OFFICE_PREVIEW_MAX_BYTES}
      onLoadAnyway={() => setAllowLarge(true)}
      onReady={props.onPreviewReady}
      onUnavailable={props.onPreviewError}
    />
  );
}

function OfficeDocument(props: {
  src: string;
  kind: OfficePreviewKind;
  limit: number;
  onLoadAnyway: () => void;
  onReady: (() => void) | undefined;
  /** The file could not be read at all, as opposed to a document the viewer cannot show. */
  onUnavailable: (() => void) | undefined;
}) {
  const { src, kind, limit } = props;
  const [failure, setFailure] = useState<Failure | null>(null);
  const [prepared, setPrepared] = useState<PreparedOfficeFile>();
  const [details, setDetails] = useState("");
  const handleReady = useStableCallback(() => props.onReady?.());
  const handleError = useStableCallback((cause: unknown) => {
    const code = isPreviewError(cause) ? cause.code : undefined;
    setFailure({ message: previewErrorText(cause), tooLarge: code === "document-too-large" });
    if (code === "document-unavailable") props.onUnavailable?.();
    else props.onReady?.();
  });

  useEffect(() => {
    const controller = new AbortController();
    const worker = new Worker(new URL("./officePreview.worker.ts", import.meta.url), {
      type: "module",
    });
    let timer: ReturnType<typeof setTimeout> | undefined;
    const fail = (cause: unknown) => {
      if (controller.signal.aborted) return;
      stop();
      handleError(cause);
    };
    const stop = () => {
      clearTimeout(timer);
      controller.abort();
      worker.terminate();
    };
    worker.addEventListener("error", () => fail(new Error("Could not load the Office viewer.")));
    worker.addEventListener("messageerror", () =>
      fail(new Error("Could not read the Office viewer response.")),
    );
    worker.addEventListener("message", (event: MessageEvent<OfficeWorkerResult>) => {
      if (controller.signal.aborted) return;
      const result = event.data;
      if (result.type === "error") {
        fail(new Error(previewFailureText(result)));
        return;
      }
      stop();
      setPrepared(result);
      handleReady();
    });
    readBoundedDocument(src, controller.signal, limit)
      .then((bytes) => {
        if (controller.signal.aborted) return;
        timer = setTimeout(
          () => fail(new Error("This document took too long to preview. Open it in another app.")),
          PREPARE_TIMEOUT_MS,
        );
        worker.postMessage({ kind, bytes }, [bytes]);
      })
      .catch(fail);
    return stop;
  }, [src, kind, limit, handleError, handleReady]);

  if (failure) return <OfficeFailure failure={failure} onLoadAnyway={props.onLoadAnyway} />;
  if (!prepared) return <FileSurfaceLoading />;
  const Viewer = kind === "docx" ? WordDocument : Presentation;
  return (
    <div className="flex min-h-0 flex-1 flex-col">
      {details && kind !== "pptx" ? (
        <div className={FILE_SURFACE_SUBHEADER_CLASS} aria-live="polite">
          {details}
        </div>
      ) : null}
      {prepared.truncated ? (
        <FileSurfaceNotice>
          Only part of this document is shown. Open it in another app to read all of it.
        </FileSurfaceNotice>
      ) : null}
      <Suspense fallback={<FileSurfaceLoading />}>
        {prepared.view ? (
          <Spreadsheet
            bytes={prepared.bytes}
            view={prepared.view}
            onDetails={setDetails}
            onError={handleError}
          />
        ) : (
          <Viewer bytes={prepared.bytes} onDetails={setDetails} onError={handleError} />
        )}
      </Suspense>
    </div>
  );
}

function OfficeFailure(props: { failure: Failure; onLoadAnyway?: () => void }) {
  return (
    <div
      role="alert"
      className="flex min-h-0 flex-1 flex-col items-center justify-center gap-2 px-6 text-center"
    >
      <TriangleAlertIcon className="size-5 text-destructive/80" aria-hidden="true" />
      <p className="max-w-sm text-ui text-muted-foreground">{props.failure.message}</p>
      {props.failure.tooLarge && props.onLoadAnyway ? (
        <Button type="button" size="xs" variant="outline" onClick={props.onLoadAnyway}>
          Load anyway
        </Button>
      ) : null}
    </div>
  );
}
