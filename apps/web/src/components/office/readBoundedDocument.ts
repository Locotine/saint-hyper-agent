import { PreviewError } from "./previewFailure";

/** Downloads a document, giving up as soon as it is known to be larger than `limit`. */
export async function readBoundedDocument(src: string, signal: AbortSignal, limit: number) {
  const response = await fetch(src, { signal }).catch(() => {
    signal.throwIfAborted();
    throw new PreviewError({ code: "document-unavailable" });
  });
  if (!response.ok || !response.body) {
    void response.body?.cancel().catch(() => undefined);
    throw new PreviewError({ code: "document-unavailable" });
  }
  const chunks: Uint8Array<ArrayBuffer>[] = [];
  const reader = response.body.getReader();
  let size = 0;
  try {
    // A compressed or chunked answer states no usable length, so the bytes are counted too.
    if (Number(response.headers.get("content-length")) > limit)
      throw new PreviewError({ code: "document-too-large" });
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      size += value.length;
      if (size > limit) throw new PreviewError({ code: "document-too-large" });
      chunks.push(value);
    }
  } finally {
    await reader.cancel().catch(() => undefined);
  }
  return new Blob(chunks).arrayBuffer();
}
