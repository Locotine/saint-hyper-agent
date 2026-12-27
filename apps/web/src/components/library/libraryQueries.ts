// FILE: libraryQueries.ts
// Purpose: Reads the files of every chat page by page, and gives each one a URL to show it from.
// Layer: Web library data
// Exports: libraryFilesQueryOptions, uniqueLibraryItems, useLibraryFileUrl

import type { FileLibraryItem, FileLibraryKind, FileLibraryListResult } from "@saint/contracts";
import { infiniteQueryOptions, useQuery } from "@tanstack/react-query";
import { useCallback, useState } from "react";

import { buildLocalImageUrl } from "~/lib/localImageUrls";
import {
  isLocalPreviewGrantUsable,
  projectLocalPreviewGrantQueryOptions,
} from "~/lib/projectReactQuery";
import { toAttachmentPreviewUrl } from "~/lib/wsHttpUrl";
import { ensureLocalNativeApi } from "~/nativeApi";
import { attachmentPreviewRoutePath } from "~/storeNormalization";

const PAGE_SIZE = 60;

export const libraryFilesQueryOptions = (kind: FileLibraryKind | null, search: string) =>
  infiniteQueryOptions({
    queryKey: ["library", "files", kind, search] as const,
    queryFn: ({ pageParam }) =>
      ensureLocalNativeApi().library.list({
        limit: PAGE_SIZE,
        ...(kind ? { kind } : {}),
        ...(search ? { search } : {}),
        ...(pageParam === null ? {} : { cursor: pageParam }),
      }),
    initialPageParam: null as number | null,
    getNextPageParam: (page) => page.nextCursor,
    // Chats add files while the page is closed.
    staleTime: 0,
    refetchOnWindowFocus: false,
  });

/** A file named in two pages shows once, at its newest mention. */
export function uniqueLibraryItems(
  pages: readonly FileLibraryListResult[] | undefined,
): FileLibraryItem[] {
  const items = new Map<string, FileLibraryItem>();
  for (const page of pages ?? []) {
    for (const item of page.items) if (!items.has(item.id)) items.set(item.id, item);
  }
  return [...items.values()];
}

/**
 * Where the file loads from. A file outside its chat's folder needs a grant, asked for only after
 * the plain URL failed, and `url` is null until it is there. `failed` is true once that did not
 * help either.
 */
export function useLibraryFileUrl(item: FileLibraryItem) {
  const [refusals, setRefusals] = useState(0);
  const onError = useCallback(() => setRefusals((count) => Math.min(count + 1, 2)), []);
  const path = item.path ?? null;
  const grantQuery = useQuery({
    ...projectLocalPreviewGrantQueryOptions({ path, enabled: refusals === 1 }),
    refetchInterval: false,
    retry: false,
  });
  const grant =
    refusals > 0 && isLocalPreviewGrantUsable(grantQuery.data) ? grantQuery.data?.grant : undefined;
  const url = item.attachmentId
    ? toAttachmentPreviewUrl(attachmentPreviewRoutePath(item.attachmentId))
    : buildLocalImageUrl({
        // The builder decodes its input, and this is a real file name.
        src: (path ?? "").replaceAll("%", "%25"),
        cwd: item.folder ?? undefined,
        grant,
      });
  const waiting = refusals === 1 && path !== null && !grant && !grantQuery.isError;
  return {
    url: waiting ? null : url,
    failed: refusals > 1 || (refusals === 1 && (path === null || grantQuery.isError)),
    onError,
  };
}
