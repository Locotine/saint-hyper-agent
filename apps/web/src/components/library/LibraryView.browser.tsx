import type { FileLibraryItem, FileLibraryListInput } from "@saint/contracts";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { render } from "vitest-browser-react";

import "../../index.css";

const fixture = vi.hoisted(() => ({
  list: vi.fn(),
  grant: vi.fn(),
  navigate: vi.fn(),
  download: vi.fn(async (_input: { url: string; filename: string }) => {}),
}));
vi.mock("~/lib/browserDownload", () => ({ downloadUrlAsBlob: fixture.download }));
vi.mock("~/nativeApi", () => {
  const api = {
    library: { list: fixture.list },
    projects: { createLocalFilePreviewGrant: fixture.grant },
  };
  const get = () => api;
  return {
    ensureLocalNativeApi: get,
    readLocalNativeApi: get,
    ensureNativeApi: get,
    readNativeApi: get,
  };
});
vi.mock("~/hosts/hostApi", () => ({
  apiFor: () => ({ projects: { createLocalFilePreviewGrant: fixture.grant } }),
}));
vi.mock("@tanstack/react-router", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tanstack/react-router")>()),
  useNavigate: () => fixture.navigate,
}));
vi.mock("../RouteInsetSurface", () => ({
  RouteInsetSurface: ({ children }: { children: import("react").ReactNode }) => (
    <div>{children}</div>
  ),
}));
vi.mock("../RouteSurface", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../RouteSurface")>()),
  RouteSurfaceHeader: () => null,
}));
// One pixel.
const PIXEL =
  "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
vi.mock("~/lib/wsHttpUrl", () => {
  const same = (path: string) => path;
  const onHost = (_hostId: string, path: string) => path;
  return {
    buildTimeWsUrl: same,
    resolveWsHttpUrl: same,
    resolveHostHttpUrlOrNull: onHost,
    resolveHostHttpUrl: onHost,
    toAttachmentPreviewUrl: () => PIXEL,
    isHostAttachmentPath: same,
    hostAttachmentPreviewUrl: same,
  };
});
vi.mock("~/lib/localImageUrls", async (importOriginal) => ({
  ...(await importOriginal<typeof import("~/lib/localImageUrls")>()),
  // Outside the chat's folder: refused without a grant.
  buildLocalImageUrl: (input: { grant?: string }) =>
    input.grant ? `${PIXEL}#${input.grant}` : "data:image/png;base64,bm8=",
}));

import { LibraryView } from "./LibraryView";

const file = (id: string, rest: Partial<FileLibraryItem>): FileLibraryItem =>
  ({
    id,
    kind: "image",
    name: `${id}.png`,
    sizeBytes: 2048,
    origin: "agent",
    folder: "/work",
    threadId: "t1",
    threadTitle: "Quarterly numbers",
    projectId: "p1",
    messageId: "m1",
    createdAt: new Date().toISOString(),
    ...rest,
  }) as FileLibraryItem;

async function show() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  await render(
    <QueryClientProvider client={client}>
      <LibraryView />
    </QueryClientProvider>,
  );
}

beforeEach(() => {
  vi.clearAllMocks();
  fixture.grant.mockResolvedValue({
    grant: "g1",
    expiresAt: new Date(Date.now() + 600_000).toISOString(),
  });
});

it("shows files once, opens pictures, and leads to the chat they came from", async () => {
  const shot = file("shot", { attachmentId: "a1" });
  fixture.list.mockImplementation(async ({ cursor }: FileLibraryListInput) =>
    cursor === undefined
      ? {
          items: [
            shot,
            file("far", { path: "/elsewhere/far.png" }),
            file("sheet", { kind: "file", name: "sheet.xlsx", path: "/work/sheet.xlsx" }),
          ],
          nextCursor: 7,
        }
      : { items: [shot, file("old", { attachmentId: "a2" })], nextCursor: null },
  );
  await show();
  await expect.element(page.getByRole("button", { name: "Open: shot.png" })).toBeVisible();

  // A picture outside the chat's folder shows once access was granted.
  await vi.waitFor(() =>
    expect(document.querySelector<HTMLImageElement>('img[src$="#g1"]')?.naturalWidth).toBe(1),
  );
  expect(fixture.grant).toHaveBeenCalledExactlyOnceWith({ path: "/elsewhere/far.png" });

  await page.getByRole("button", { name: "Show more" }).click();
  await expect.element(page.getByRole("button", { name: "Open: old.png" })).toBeVisible();
  expect(page.getByRole("button", { name: "Open: shot.png" }).elements()).toHaveLength(1);
  expect(page.getByRole("button", { name: "Show more" }).elements()).toHaveLength(0);

  await page.getByRole("button", { name: "Open: shot.png" }).click();
  await expect.element(page.getByRole("dialog")).toBeVisible();
  await page.getByRole("button", { name: "Close image preview" }).last().click();
  await expect.element(page.getByRole("dialog")).not.toBeInTheDocument();

  // Nothing here can show a spreadsheet, and a browser cannot reveal it in its folder.
  await page.getByRole("button", { name: "Download: sheet.xlsx" }).click();
  await vi.waitFor(() =>
    expect(fixture.download).toHaveBeenCalledExactlyOnceWith({
      url: "/api/workspace/download?cwd=%2Fwork&path=sheet.xlsx",
      filename: "sheet.xlsx",
    }),
  );
  expect(fixture.navigate).not.toHaveBeenCalled();
  await page.getByRole("button", { name: "Open chat: Quarterly numbers" }).last().click();
  expect(fixture.navigate).toHaveBeenLastCalledWith({
    to: "/$threadId",
    params: { threadId: "t1" },
  });
});

it("asks for one kind and keeps looking while a page holds no match", async () => {
  fixture.list.mockImplementation(async ({ kind, search, cursor }: FileLibraryListInput) => {
    if (kind !== "pdf") return { items: [], nextCursor: null };
    if (search) return { items: [], nextCursor: null };
    if (cursor === undefined) return { items: [], nextCursor: 5 };
    return { items: [file("doc", { kind: "pdf", name: "doc.pdf" })], nextCursor: null };
  });
  await show();
  await expect.element(page.getByText("Nothing here yet.", { exact: false })).toBeVisible();
  await page.getByRole("button", { name: "PDFs" }).click();
  await expect.element(page.getByRole("button", { name: "Open: doc.pdf" })).toBeVisible();
  await page.getByRole("textbox", { name: "Search files" }).fill("none");
  await expect.element(page.getByText("No files match.")).toBeVisible();
  expect(fixture.list).toHaveBeenLastCalledWith({ limit: 60, kind: "pdf", search: "none" });
});

it("says why it could not read the files and tries again", async () => {
  fixture.list.mockRejectedValueOnce(new Error("Database is busy"));
  fixture.list.mockResolvedValue({
    items: [file("shot", { attachmentId: "a1" })],
    nextCursor: null,
  });
  await show();
  await expect.element(page.getByRole("alert")).toHaveTextContent("Database is busy");
  await page.getByRole("button", { name: "Try again" }).click();
  await expect.element(page.getByRole("button", { name: "Open: shot.png" })).toBeVisible();
});
