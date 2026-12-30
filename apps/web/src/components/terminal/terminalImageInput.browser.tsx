import { LOCAL_HOST_ID, type HostId } from "@saint/shared/hostId";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

import { hostConnections } from "~/hosts/hostConnectionRegistry";
import { quoteTerminalPath } from "./terminalImageInput";
import { createRuntimeEntry, disposeRuntimeEntry } from "./terminalRuntime";
import type { TerminalRuntimeEntry } from "./terminalRuntimeTypes";

const PNG = new File([new Uint8Array([1, 2, 3])], "shot.png", { type: "image/png" });
const PNG_URL = "data:image/png;base64,iVBORw0KGgo=";
const realFetch = window.fetch;
const uploads: string[] = [];
let typed = "";
let answer: () => Response;
let entries: TerminalRuntimeEntry[] = [];

beforeEach(() => {
  uploads.length = 0;
  typed = "";
  answer = () => Response.json({ path: '/home/a b/it"s $1.png' }, { status: 201 });
  window.nativeApi = {
    terminal: {
      write: async ({ data }: { data: string }) => void (typed += data),
      onEvent: () => () => {},
    },
  } as never;
  vi.spyOn(window, "fetch").mockImplementation(async (input, init) => {
    if (String(input).startsWith("data:")) return realFetch(input, init);
    uploads.push(String(input));
    return answer();
  });
});

afterEach(() => {
  for (const entry of entries) disposeRuntimeEntry(entry);
  entries = [];
  vi.restoreAllMocks();
  delete (window as { nativeApi?: unknown }).nativeApi;
  delete (window as { desktopBridge?: unknown }).desktopBridge;
  document.body.innerHTML = "";
});

function open(hostId: HostId = LOCAL_HOST_ID) {
  const entry = createRuntimeEntry({
    runtimeKey: "k",
    hostId,
    threadId: "t 1",
    terminalId: "main",
    terminalLabel: "Terminal",
    cwd: "/",
    callbacks: {
      onSessionExited: () => {},
      onTerminalMetadataChange: () => {},
      onTerminalActivityChange: () => {},
    },
  });
  entries.push(entry);
  document.body.append(entry.wrapper);
  return entry;
}

function clipboard(read: () => Promise<string | null>) {
  (window as { desktopBridge?: unknown }).desktopBridge = {
    clipboard: { readImagePngDataUrl: read },
  };
}

function transfer(...content: Array<File | string>) {
  const data = new DataTransfer();
  for (const part of content) {
    if (typeof part === "string") data.setData("text/plain", part);
    else data.items.add(part);
  }
  return data;
}

function paste(entry: TerminalRuntimeEntry, ...content: Array<File | string>) {
  const event = new ClipboardEvent("paste", {
    clipboardData: transfer(...content),
    bubbles: true,
    cancelable: true,
  });
  entry.terminal.textarea!.dispatchEvent(event);
}

function press(entry: TerminalRuntimeEntry, key: string, keyCode: number, ctrlKey = false) {
  const init = { key, keyCode, ctrlKey, bubbles: true, cancelable: true };
  entry.terminal.textarea!.dispatchEvent(new KeyboardEvent("keydown", init));
}

const PATH = '"/home/a b/it\\"s \\$1.png" ';

it("types the quoted path of a pasted picture and leaves text as it was", async () => {
  const entry = open();
  paste(entry, PNG);
  await expect.poll(() => typed).toBe(PATH);
  expect(new URL(uploads[0]!).pathname).toBe("/api/terminal/image");
  expect(new URL(uploads[0]!).searchParams.get("threadId")).toBe("t 1");

  typed = "";
  paste(entry, "ls -la");
  await expect.poll(() => typed).toBe("ls -la");
  // A table is copied as text and as its picture.
  typed = "";
  paste(entry, "a\tb\nc\td", PNG);
  await expect.poll(() => typed).toBe("a\tb\rc\td");
  expect(uploads).toHaveLength(1);
});

it("takes dropped pictures and leaves other files alone", async () => {
  const entry = open();
  const drop = (...files: File[]) => {
    const init = { dataTransfer: transfer(...files), bubbles: true, cancelable: true };
    const event = new DragEvent("drop", init);
    entry.terminal.element!.dispatchEvent(event);
    return event.defaultPrevented;
  };
  expect(drop(new File(["x"], "a.txt", { type: "text/plain" }))).toBe(false);
  expect(drop(PNG, PNG)).toBe(true);
  await expect.poll(() => typed).toBe(PATH + PATH);
});

it("sends Ctrl+V on, before what follows it, unless the clipboard holds a picture", async () => {
  let found!: (url: string | null) => void;
  clipboard(() => new Promise((resolve) => (found = resolve)));
  const entry = open();
  press(entry, "v", 86, true);
  entry.terminal.input("j");
  await new Promise((resolve) => setTimeout(resolve, 50));
  expect(typed).toBe("");
  found(null);
  await expect.poll(() => typed).toBe("\u0016j");

  typed = "";
  press(entry, "v", 86, true);
  found(PNG_URL);
  await expect.poll(() => typed).toBe(PATH);
});

it("asks the desktop when Ctrl+Shift+V brings no paste event", async () => {
  clipboard(async () => PNG_URL);
  const entry = open();
  const init = { key: "V", keyCode: 86, ctrlKey: true, shiftKey: true, bubbles: true };
  entry.terminal.textarea!.dispatchEvent(new KeyboardEvent("keydown", init));
  await expect.poll(() => typed).toBe(PATH);
});

it("sends a host's picture to that host and says when Saint there is too old", async () => {
  const host = "ssh:box" as HostId;
  answer = () => new Response("no", { status: 404 });
  const entry = open(host);
  vi.spyOn(hostConnections, "peek").mockReturnValue({
    explicitUrl: "ws://127.0.0.1:4555/ws?token=secret",
  } as never);
  const written = vi.spyOn(entry.terminal, "write");
  paste(entry, PNG);
  await expect.poll(() => uploads).toHaveLength(1);
  const url = new URL(uploads[0]!);
  expect([url.host, url.searchParams.get("token")]).toEqual(["127.0.0.1:4555", "secret"]);
  await expect.poll(() => written.mock.calls.flat().join("")).toContain("too old for pictures");
  expect(typed).toBe("");
});

it("quotes Windows paths without escapes", () => {
  expect(quoteTerminalPath("C:\\Users\\a b\\i.png")).toBe('"C:\\Users\\a b\\i.png"');
});
