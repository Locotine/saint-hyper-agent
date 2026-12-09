// FILE: browserDownload.ts
// Purpose: Browser-side file download helpers that keep failed downloads inside the app.
// Layer: Web utility
// Exports: downloadBlob, downloadUrlAsBlob
// Depends on: DOM anchor downloads and Fetch.

const BLOB_DOWNLOAD_REVOKE_DELAY_MS = 60_000;

export function downloadBlob(blob: Blob, filename: string): void {
  const url = URL.createObjectURL(blob);
  const revoke = () => URL.revokeObjectURL(url);
  try {
    const link = document.createElement("a");
    link.href = url;
    link.download = filename.trim() || "download";
    document.body.appendChild(link);
    link.click();
    link.remove();
  } catch (error) {
    revoke();
    throw error;
  }
  // macOS WKWebView and Safari start `<a download>` asynchronously; revoking the
  // blob URL on the same tick aborts the download before it begins.
  globalThis.setTimeout(revoke, BLOB_DOWNLOAD_REVOKE_DELAY_MS);
}

const MAX_ERROR_DETAIL_CHARS = 300;

// Routes like /api/thread-export return a human-readable reason in the body
// (e.g. 409 while a turn is running); surface it instead of the bare status.
async function downloadResponseError(response: Response): Promise<Error> {
  const statusText = response.statusText ? ` ${response.statusText}` : "";
  let detail = "";
  try {
    detail = (await response.text()).trim();
  } catch {
    detail = "";
  }
  const suffix = detail.length > 0 && detail.length <= MAX_ERROR_DETAIL_CHARS ? ` ${detail}` : "";
  return new Error(`Download failed with HTTP ${response.status}${statusText}.${suffix}`);
}

function filenameFromContentDisposition(headerValue: string | null): string | null {
  if (!headerValue) return null;

  const match = /(?:^|;)\s*filename\s*=\s*(?:"([^"]*)"|([^;]*))/i.exec(headerValue);
  const filename = (match?.[1] ?? match?.[2] ?? "").trim();
  return filename.length > 0 ? filename : null;
}

// Fetches a local artifact before saving it so server 404/auth errors cannot
// navigate the main Electron renderer away from the app.
export async function downloadUrlAsBlob(input: {
  readonly url: string;
  readonly filename: string;
}): Promise<void> {
  const response = await fetch(input.url);
  if (!response.ok) {
    throw await downloadResponseError(response);
  }
  const filename = filenameFromContentDisposition(response.headers.get("Content-Disposition"));
  downloadBlob(await response.blob(), filename ?? input.filename);
}
