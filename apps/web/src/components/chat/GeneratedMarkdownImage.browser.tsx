import "../../index.css";

import type { NativeApi } from "@saint/contracts";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { HttpResponse, http } from "msw";
import { setupWorker } from "msw/browser";
import { afterAll, afterEach, beforeAll, beforeEach, expect, it, vi } from "vitest";
import { cdp } from "vitest/browser";
import { render } from "vitest-browser-react";

import ChatMarkdown from "../ChatMarkdown";
import { downloadUrlAsBlob } from "~/lib/browserDownload";
import { clearRememberedImageSizes } from "~/lib/imageSizeMemory";
import { projectLocalPreviewGrantQueryOptions } from "~/lib/projectReactQuery";
import { GeneratedMarkdownImage } from "./GeneratedMarkdownImage";

vi.mock("~/lib/browserDownload", async (importOriginal) => {
  const actual = await importOriginal<typeof import("~/lib/browserDownload")>();
  return {
    ...actual,
    downloadUrlAsBlob: vi.fn(async ({ url }: { url: string }) => {
      const response = await fetch(url);
      if (!response.ok) throw new Error(`Download failed: ${response.status}`);
      expect((await response.arrayBuffer()).byteLength).toBeGreaterThan(0);
    }),
  };
});

// Use screenshot-sized bytes so the owner tests exercise actual preview geometry.
const canvas = new OffscreenCanvas(1024, 256);
canvas.getContext("2d")!.fillRect(0, 0, 1024, 256);
const png = new Uint8Array(await (await canvas.convertToBlob({ type: "image/png" })).arrayBuffer());
const desktopPath = "/Users/tester/Desktop/simulator shot.png";
const grants = new Map<string, string>();
const requests: URL[] = [];
let nextGrant = 0;
const createLocalFilePreviewGrant = vi.fn(async ({ path }: { path: string }) => {
  if (path.includes("missing")) throw new Error("Preview file not found.");
  const grant = `grant-${++nextGrant}`;
  grants.set(grant, path);
  return { grant, expiresAt: new Date(Date.now() + 120_000).toISOString() };
});
const worker = setupWorker(
  http.get("*/api/local-image", ({ request }) => {
    const url = new URL(request.url);
    requests.push(url);
    const path = url.searchParams.get("path") ?? "";
    const allowed =
      path === "./workspace.png" || grants.get(url.searchParams.get("grant") ?? "") === path;
    return allowed
      ? new HttpResponse(png.slice(), { headers: { "Content-Type": "image/png" } })
      : new HttpResponse(null, { status: 404 });
  }),
);
let client: QueryClient;
let previousNativeApi: PropertyDescriptor | undefined;

beforeAll(async () => {
  await worker.start({ quiet: true, onUnhandledRequest: "bypass" });
});
afterAll(() => worker.stop());
beforeEach(() => {
  clearRememberedImageSizes();
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  previousNativeApi = Object.getOwnPropertyDescriptor(window, "nativeApi");
  Object.defineProperty(window, "nativeApi", {
    configurable: true,
    value: { projects: { createLocalFilePreviewGrant } } as unknown as NativeApi,
  });
  grants.clear();
  requests.length = 0;
  vi.clearAllMocks();
});
afterEach(() => {
  client.clear();
  if (previousNativeApi) Object.defineProperty(window, "nativeApi", previousNativeApi);
  else Reflect.deleteProperty(window, "nativeApi");
});

function image(src: string, onImageExpand = vi.fn()) {
  return (
    <QueryClientProvider client={client}>
      <GeneratedMarkdownImage
        src={src}
        alt="Simulator screenshot"
        cwd="/Users/tester/project"
        onImageExpand={onImageExpand}
      />
    </QueryClientProvider>
  );
}

async function expectReady() {
  await vi.waitFor(
    () => {
      expect(document.querySelector(".chat-generated-image")?.getAttribute("data-status")).toBe(
        "ready",
      );
      expect(
        document.querySelector<HTMLImageElement>(".chat-generated-image__img")?.naturalWidth,
      ).toBe(1024);
    },
    { timeout: 5_000 },
  );
}

it("does not poll or reload a loaded image when another consumer renews its grant", async () => {
  await render(image(desktopPath));
  await expectReady();
  const src = document.querySelector<HTMLImageElement>(".chat-generated-image__img")!.src;
  const requestCount = requests.length;
  vi.useFakeTimers();
  try {
    await vi.advanceTimersByTimeAsync(65_000);
    expect(createLocalFilePreviewGrant).toHaveBeenCalledOnce();
    expect(requests).toHaveLength(requestCount);
    client.setQueryData(projectLocalPreviewGrantQueryOptions({ path: desktopPath }).queryKey, {
      grant: "renewed-in-file-pane",
      expiresAt: new Date(Date.now() + 120_000).toISOString(),
    });
    await vi.advanceTimersByTimeAsync(1);
    expect(document.querySelector<HTMLImageElement>(".chat-generated-image__img")!.src).toBe(src);
  } finally {
    vi.useRealTimers();
  }
});

it("requests a fresh grant after HTTP denial even with an unexpired cached token", async () => {
  client.setQueryData(projectLocalPreviewGrantQueryOptions({ path: desktopPath }).queryKey, {
    grant: "from-before-server-restart",
    expiresAt: new Date(Date.now() + 120_000).toISOString(),
  });
  await render(image(desktopPath));
  await expectReady();
  expect(createLocalFilePreviewGrant).toHaveBeenCalledExactlyOnceWith({ path: desktopPath });
  expect(
    requests.some((url) => url.searchParams.get("grant") === "from-before-server-restart"),
  ).toBe(false);
});

it("retries an interrupted grant request without retrying permanent missing-file errors", async () => {
  createLocalFilePreviewGrant.mockRejectedValueOnce(
    Object.assign(new Error("Transport interrupted"), { retryable: true }),
  );
  await render(image(desktopPath));
  await expectReady();
  expect(createLocalFilePreviewGrant).toHaveBeenCalledTimes(2);
});

it("recovers a Desktop screenshot after HTTP denial using the exact decoded file grant", async () => {
  await render(image("file:///Users/tester/Desktop/simulator%20shot.png"));
  await expectReady();
  expect(createLocalFilePreviewGrant).toHaveBeenCalledExactlyOnceWith({ path: desktopPath });
  expect(requests[0]?.searchParams.get("grant")).toBeNull();
  expect(
    requests.some((url) => grants.get(url.searchParams.get("grant") ?? "") === desktopPath),
  ).toBe(true);
});

it("keeps workspace images on the HTTP-only path", async () => {
  await render(image("./workspace.png"));
  await expectReady();
  expect(createLocalFilePreviewGrant).not.toHaveBeenCalled();
});

it("renews the grant before downloading after the server has lost its old grants", async () => {
  const screen = await render(image(desktopPath));
  await expectReady();
  grants.clear();
  await screen.getByRole("link", { name: "Download generated image" }).click();
  await vi.waitFor(() => expect(downloadUrlAsBlob).toHaveBeenCalledOnce());
  await vi.mocked(downloadUrlAsBlob).mock.results[0]?.value;
  expect(createLocalFilePreviewGrant).toHaveBeenCalledTimes(2);
  await vi.waitFor(() =>
    expect(
      requests.some(
        (url) =>
          url.searchParams.get("download") === "1" &&
          grants.get(url.searchParams.get("grant") ?? "") === desktopPath,
      ),
    ).toBe(true),
  );
});

it("renews the grant for the expanded image too", async () => {
  const expand = vi.fn();
  const screen = await render(image(desktopPath, expand));
  await expectReady();
  grants.clear();
  await screen.getByRole("button", { name: "Expand generated image" }).click();
  await vi.waitFor(() => expect(expand).toHaveBeenCalledOnce());
  const url = new URL(expand.mock.calls[0]![0].images[0].src);
  expect(grants.get(url.searchParams.get("grant") ?? "")).toBe(desktopPath);
});

it("keeps missing absolute files in the error card without repeated grant requests", async () => {
  const screen = await render(image("/Users/tester/Desktop/missing.png"));
  await expect.element(screen.getByText("Couldn’t open this image")).toBeVisible();
  expect(createLocalFilePreviewGrant).toHaveBeenCalledOnce();
});

it("does not request an absolute-file grant for a missing relative image", async () => {
  const screen = await render(image("./missing.png"));
  await expect.element(screen.getByText("Couldn’t open this image")).toBeVisible();
  expect(createLocalFilePreviewGrant).not.toHaveBeenCalled();
});

it("resets recovery across source changes and returns to a previously failed source", async () => {
  const screen = await render(image("/Users/tester/Desktop/missing.png"));
  await expect.element(screen.getByText("Couldn’t open this image")).toBeVisible();
  await screen.rerender(image("./workspace.png"));
  await expectReady();
  await screen.rerender(image(desktopPath));
  await expectReady();
  await screen.rerender(image("./workspace.png"));
  await expectReady();
  expect(document.querySelector<HTMLImageElement>(".chat-generated-image__img")?.src).not.toContain(
    "grant=",
  );
});

it.each([
  { src: "./workspace.png", expandable: true },
  { src: "./missing.png", expandable: true },
  { src: "file:///Users/tester/Desktop/simulator%20shot.png", expandable: false },
])("lets a linked local image follow its link ($src)", async ({ src, expandable }) => {
  const expand = vi.fn();
  let releaseLoading: (() => void) | undefined;
  if (src.includes("missing")) {
    const pendingResponse = new Promise<void>((resolve) => {
      releaseLoading = resolve;
    });
    worker.use(
      http.get(
        "*/api/local-image",
        async () => {
          await pendingResponse;
          return new HttpResponse(null, { status: 404 });
        },
        { once: true },
      ),
    );
  }
  const screen = await render(
    <QueryClientProvider client={client}>
      <ChatMarkdown
        text={`[![Simulator screenshot](${src})](https://example.com/screenshot)`}
        style={{ width: 800 }}
        cwd="/Users/tester/project"
        onImageExpand={expandable ? expand : undefined}
      />
    </QueryClientProvider>,
  );
  const img = screen.getByRole("img", { name: "Simulator screenshot" });
  if (releaseLoading) {
    try {
      expect((img.element() as HTMLImageElement).complete).toBe(false);
      expect(img.element().getBoundingClientRect().width).toBeLessThanOrEqual(255);
      expect(getComputedStyle(img.element()).opacity).toBe("1");
    } finally {
      releaseLoading();
    }
  }
  await vi.waitFor(() => {
    const element = img.element() as HTMLImageElement;
    expect(element.complete).toBe(true);
    expect(element.naturalWidth).toBe(src.includes("missing") ? 0 : 1024);
  });
  const width = img.element().getBoundingClientRect().width;
  expect(width).toBeGreaterThan(0);
  expect(width).toBeLessThanOrEqual(255);
  if (!src.includes("missing")) expect(width).toBe(255);
  let cancelledBeforeNavigation: boolean | undefined;
  const observeClick = (event: MouseEvent) => {
    cancelledBeforeNavigation = event.defaultPrevented;
    // Observe browser activation without opening an external test tab.
    event.preventDefault();
  };
  document.addEventListener("click", observeClick, { once: true });
  try {
    await img.click();
  } finally {
    document.removeEventListener("click", observeClick);
  }
  expect(cancelledBeforeNavigation).toBe(false);
  expect(expand).not.toHaveBeenCalled();
  const link = screen.getByRole("link", { name: "Simulator screenshot" }).element();
  expect(link.getAttribute("href")).toBe("https://example.com/screenshot");
  expect(link.querySelector("button, a")).toBeNull();
  if (src.startsWith("file:")) {
    expect(createLocalFilePreviewGrant).toHaveBeenCalledExactlyOnceWith({ path: desktopPath });
    const url = new URL((img.element() as HTMLImageElement).src);
    expect(grants.get(url.searchParams.get("grant") ?? "")).toBe(desktopPath);
  } else {
    expect(createLocalFilePreviewGrant).not.toHaveBeenCalled();
  }
});

const twoFrames = () =>
  new Promise<void>((resolve) =>
    requestAnimationFrame(() => requestAnimationFrame(() => resolve())),
  );

it.each([
  ["local", "./workspace.png"],
  ["remote", "https://images.example/remote.png"],
])("gives a %s image its loaded size on remount before the bytes arrive", async (_kind, src) => {
  let release!: () => void;
  let pending = Promise.resolve();
  const serve = async () => {
    await pending;
    return new HttpResponse(png.slice(), {
      headers: { "Content-Type": "image/png", "Cache-Control": "no-store" },
    });
  };
  worker.use(
    http.get("*/api/local-image", serve),
    http.get("https://images.example/remote.png", serve),
  );
  const row = (visit: number) => (
    <QueryClientProvider client={client}>
      <div key={visit} data-row style={{ width: 400 }}>
        <ChatMarkdown text={`![shot](${src})`} cwd="/Users/tester/project" />
      </div>
    </QueryClientProvider>
  );
  const box = () => {
    const { width, height } = document.querySelector("[data-row] img")!.getBoundingClientRect();
    return { width, height, row: document.querySelector("[data-row]")!.clientHeight };
  };
  const setCacheDisabled = (cacheDisabled: boolean) =>
    (cdp() as unknown as { send: (method: string, params?: object) => Promise<unknown> }).send(
      "Network.setCacheDisabled",
      { cacheDisabled },
    );
  const screen = await render(row(0));
  try {
    await expect
      .poll(() => document.querySelector<HTMLImageElement>("[data-row] img")?.naturalWidth)
      .toBe(1024);
    await twoFrames();
    const loaded = box();
    expect(loaded.height).toBeGreaterThan(20);

    pending = new Promise((resolve) => {
      release = resolve;
    });
    // Chromium would otherwise hand the new element the decoded image it still holds in memory.
    await setCacheDisabled(true);
    await screen.rerender(row(1));
    expect(document.querySelector<HTMLImageElement>("[data-row] img")!.naturalWidth).toBe(0);
    expect(box()).toEqual(loaded);
    expect(document.querySelector(".chat-generated-image__skeleton")).toBeNull();

    release();
    await expect
      .poll(() => document.querySelector<HTMLImageElement>("[data-row] img")?.naturalWidth)
      .toBe(1024);
    await twoFrames();
    expect(box()).toEqual(loaded);
  } finally {
    release?.();
    worker.resetHandlers();
    await setCacheDisabled(false);
    await screen.unmount();
  }
});

it("keeps the loaded size on remount while the file needs a new grant", async () => {
  const visit = (key: number) => (
    <div key={key} data-row style={{ width: 400 }}>
      {image(desktopPath)}
    </div>
  );
  const screen = await render(visit(0));
  await expectReady();
  const height = () => document.querySelector("[data-row]")!.clientHeight;
  const loadedHeight = height();

  let releaseGrant!: () => void;
  const grantHeld = new Promise<void>((resolve) => {
    releaseGrant = resolve;
  });
  const createGrant = createLocalFilePreviewGrant.getMockImplementation()!;
  createLocalFilePreviewGrant.mockImplementationOnce(async (input) => {
    await grantHeld;
    return createGrant(input);
  });

  await screen.rerender(visit(1));
  const heights: number[] = [height()];
  let frame = requestAnimationFrame(function sample() {
    heights.push(height());
    frame = requestAnimationFrame(sample);
  });
  // Paint the wait for the grant, which a fast reply hides between two frames.
  await vi.waitFor(() => expect(createLocalFilePreviewGrant).toHaveBeenCalledTimes(2));
  await twoFrames();
  releaseGrant();
  await expectReady();
  await twoFrames();
  cancelAnimationFrame(frame);
  expect(createLocalFilePreviewGrant).toHaveBeenCalledTimes(2);
  expect(new Set(heights)).toEqual(new Set([loadedHeight]));
  await screen.unmount();
});
