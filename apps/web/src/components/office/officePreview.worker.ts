import { prepareOffice } from "./officeArchive";
import type { OfficeWorkerRequest, OfficeWorkerResult } from "./officePreviewProtocol";
import { PreviewError, previewFailure } from "./previewFailure";

/** The container of password-protected documents and of the formats before Office 2007. */
function isCompoundFile(bytes: ArrayBuffer) {
  if (bytes.byteLength < 8) return false;
  const header = new DataView(bytes);
  return header.getUint32(0) === 0xd0cf11e0 && header.getUint32(4) === 0xa1b11ae1;
}

function reply(result: OfficeWorkerResult) {
  self.postMessage(result, { transfer: "bytes" in result ? [result.bytes] : [] });
}

self.addEventListener("message", (event: MessageEvent<OfficeWorkerRequest>) => {
  const { bytes, kind } = event.data;
  void (async () => {
    if (isCompoundFile(bytes)) throw new PreviewError({ code: "office-compound-file" });
    reply({ type: "ready", ...(await prepareOffice(bytes, kind)) });
  })().catch((cause: unknown) =>
    reply({ type: "error", ...previewFailure(cause, "parse-failed") }),
  );
});
