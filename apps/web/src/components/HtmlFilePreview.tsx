// FILE: HtmlFilePreview.tsx
// Purpose: Renders an HTML file served by the server's folder-scoped HTML preview
//          route: in a sandboxed iframe, or in the desktop app in a web view of its
//          own, so that a heavy page cannot freeze the app. The server streams the file, so
//          previews have no size limit, and they work in remote SSH windows
//          because the host's server reads its own files.
// Layer: Web chat/editor file-preview component
// Exports: HtmlFilePreview

import { describeErrorMessage } from "@saint/shared/errorMessages";
import { HTML_PREVIEW_ROUTE_PATH } from "@saint/shared/localPreviewFiles";
import { useQuery } from "@tanstack/react-query";

import { LOCAL_HOST_ID } from "@saint/shared/hostId";

import { apiFor, useHostId } from "~/hosts/hostScope";
import { readLocalNativeApi } from "~/nativeApi";
import { resolveHostHttpUrlOrNull } from "~/lib/wsHttpUrl";
import { isWindowsPlatform } from "~/lib/utils";
import { useHostExplicitUrl } from "./LocalImagePreview";
import { NativePageFrame } from "./NativePageFrame";
import { Button } from "./ui/button";
import { ArrowUpRightIcon } from "~/lib/icons";
import { PanelStateMessage } from "./chat/PanelStateMessage";

// Same capabilities as the response's CSP sandbox; never allow-same-origin, so
// the page cannot reach the app's storage or the server's cookies.
const HTML_PREVIEW_SANDBOX = "allow-scripts allow-forms allow-popups allow-modals allow-downloads";

export function HtmlFilePreview(props: {
  /** Absolute path of the HTML file on the server's machine. */
  absolutePath: string;
  /** Changes on reload so the frame fetches the file again. */
  cacheKey: string | number;
}) {
  // A remote host's chat previews the file on that host's server, grant included.
  const hostId = useHostId();
  const hostExplicitUrl = useHostExplicitUrl(hostId);
  void hostExplicitUrl;
  const grantQuery = useQuery({
    queryKey: ["projects", "html-preview-grant", props.absolutePath, props.cacheKey, hostId],
    queryFn: async () => {
      const api = hostId === LOCAL_HOST_ID ? readLocalNativeApi() : apiFor(hostId);
      const createGrant = api?.projects.createHtmlPreviewGrant;
      if (!createGrant) throw new Error("Update the Saint server to preview HTML files.");
      return createGrant({ path: props.absolutePath });
    },
    retry: false,
    staleTime: Infinity,
  });

  if (grantQuery.isError) {
    return (
      <PanelStateMessage density="compact" fill="flex" className="items-start justify-start p-3">
        <p className="text-left text-ui-sm text-destructive/85">
          {describeErrorMessage(
            grantQuery.error,
            "Could not open the HTML preview. The Saint server may be out of date.",
          )}
        </p>
      </PanelStateMessage>
    );
  }
  if (!grantQuery.data) return null;

  const resolvedUrl = resolveHostHttpUrlOrNull(
    hostId,
    `${HTML_PREVIEW_ROUTE_PATH}/${grantQuery.data.grant}/${encodeURIComponent(grantQuery.data.entryName)}`,
  );
  if (!resolvedUrl) {
    return (
      <PanelStateMessage density="compact" fill="flex" className="items-start justify-start p-3">
        <p className="text-left text-ui-sm text-destructive/85">This host is not connected.</p>
      </PanelStateMessage>
    );
  }
  const srcUrl = new URL(resolvedUrl, window.location.href);
  // The grant in the path authorizes the route; the server token must never
  // reach the page, whose scripts can read their own URL.
  srcUrl.searchParams.delete("token");
  const src = srcUrl.toString();
  // Chromium already gives a sandboxed iframe its own process; WebKit does not.
  const pageFrames = window.desktopBridge?.pageFrames;
  if (pageFrames && !isWindowsPlatform(navigator.platform)) {
    return <NativePageFrame src={src} title={grantQuery.data.entryName} pageFrames={pageFrames} />;
  }
  return (
    <>
      {window.desktopBridge ? null : (
        // In Safari a heavy page shares the app's process and slows it down; a tab of its own does
        // not. The response's CSP sandbox keeps the page away from the app there too.
        <div className="flex shrink-0 justify-end px-2 pb-1">
          <Button
            size="xs"
            variant="ghost"
            render={<a href={src} target="_blank" rel="noopener noreferrer" />}
          >
            Open in new tab
            <ArrowUpRightIcon className="size-3" />
          </Button>
        </div>
      )}
      <iframe
        key={src}
        title={grantQuery.data.entryName}
        src={src}
        sandbox={HTML_PREVIEW_SANDBOX}
        referrerPolicy="no-referrer"
        className="min-h-0 w-full flex-1 border-0 bg-white"
      />
    </>
  );
}
