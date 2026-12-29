// FILE: usePdfDocument.ts
// Purpose: React hook that fetches a PDF's bytes from the allowlisted local-file
//          route, loads it through the pdf.js engine, and exposes the document
//          proxy plus first-page size for layout. Owns cancellation + teardown so
//          switching files never leaks a worker-backed document.
// Layer: Web PDF rendering hook
// Exports: usePdfDocument, PdfDocumentState

import { useEffect, useState } from "react";

import { loadPdfDocument, type PDFDocumentProxy } from "./pdfEngine";
import type { PdfPageIntrinsicSize } from "./pdfZoom";

export type PdfDocumentStatus = "loading" | "ready" | "error";

export interface PdfDocumentState {
  status: PdfDocumentStatus;
  document: PDFDocumentProxy | null;
  numPages: number;
  /** Size of page 1 at scale 1, used to lay out the scroll area before render. */
  firstPageSize: PdfPageIntrinsicSize | null;
  error: string | null;
}

const INITIAL_STATE: PdfDocumentState = {
  status: "loading",
  document: null,
  numPages: 0,
  firstPageSize: null,
  error: null,
};

const OFFLINE_HOST_STATE: PdfDocumentState = {
  status: "error",
  document: null,
  numPages: 0,
  firstPageSize: null,
  error: "This host is not connected.",
};

interface PdfLoadSession {
  cancelled: boolean;
  loadedDocument: PDFDocumentProxy | null;
}

interface PdfLoadState {
  url: string | null;
  generation: number;
  state: PdfDocumentState;
}

export function usePdfDocument(url: string | null): PdfDocumentState {
  const initialStateForUrl = (targetUrl: string | null): PdfDocumentState =>
    targetUrl === null ? OFFLINE_HOST_STATE : INITIAL_STATE;
  // A generation distinguishes separate visits to the same URL. Without it,
  // A -> B -> A can briefly revive A's old proxy after B's cleanup destroyed
  // it. Adjusting keyed state during render makes the new visit loading before
  // children can observe the stale resource.
  const [storedLoad, setStoredLoad] = useState<PdfLoadState>(() => ({
    url,
    generation: 0,
    state: initialStateForUrl(url),
  }));
  const load =
    storedLoad.url === url
      ? storedLoad
      : { url, generation: storedLoad.generation + 1, state: initialStateForUrl(url) };
  if (load !== storedLoad) {
    setStoredLoad(load);
  }

  useEffect(() => {
    if (url === null) {
      return;
    }
    const session: PdfLoadSession = { cancelled: false, loadedDocument: null };
    const abortController = new AbortController();
    const generation = load.generation;

    void loadPdfIntoState(url, session, abortController, (next) => {
      setStoredLoad((current) =>
        current.url === url && current.generation === generation
          ? { ...current, state: next }
          : current,
      );
    });

    return () => {
      session.cancelled = true;
      abortController.abort();
      destroySessionDocument(session);
    };
  }, [load.generation, url]);

  return load.state;
}

function destroySessionDocument(session: PdfLoadSession): void {
  const document = session.loadedDocument;
  session.loadedDocument = null;
  if (document) {
    void document.destroy();
  }
}

// Module-level so the try/catch stays outside the compiled hook body — React
// Compiler does not yet support try/catch and would otherwise skip optimizing
// the whole hook.
async function loadPdfIntoState(
  url: string,
  session: PdfLoadSession,
  abortController: AbortController,
  setState: (state: PdfDocumentState) => void,
): Promise<void> {
  try {
    const response = await fetch(url, { signal: abortController.signal });
    if (!response.ok) {
      // The server says why it could not make a PDF of a document.
      const body: unknown = await response.json().catch(() => null);
      const reason = body && typeof body === "object" && "error" in body ? body.error : null;
      throw new Error(
        typeof reason === "string" ? reason : `Failed to load PDF (${response.status})`,
      );
    }
    const bytes = await response.arrayBuffer();
    if (session.cancelled) {
      return;
    }
    const document = await loadPdfDocument(bytes);
    session.loadedDocument = document;
    if (session.cancelled) {
      destroySessionDocument(session);
      return;
    }
    const firstPage = await document.getPage(1);
    const viewport = firstPage.getViewport({ scale: 1 });
    if (session.cancelled) {
      destroySessionDocument(session);
      return;
    }
    setState({
      status: "ready",
      document,
      numPages: document.numPages,
      firstPageSize: { width: viewport.width, height: viewport.height },
      error: null,
    });
  } catch (error) {
    if (session.cancelled || abortController.signal.aborted) {
      return;
    }
    destroySessionDocument(session);
    setState({
      status: "error",
      document: null,
      numPages: 0,
      firstPageSize: null,
      error: error instanceof Error ? error.message : "Could not open this PDF.",
    });
  }
}
