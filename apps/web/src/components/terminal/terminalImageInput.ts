// FILE: terminalImageInput.ts
// Purpose: Lets a picture be pasted or dropped into a terminal. The picture is saved on the
//          computer the terminal runs on, and its quoted path is typed at the prompt, without Enter.
// Layer: Terminal runtime utility
// Exports: attachTerminalImageInput, quoteTerminalPath

import type { HostId } from "@saint/shared/hostId";
import { TERMINAL_IMAGE_MAX_BYTES, TERMINAL_IMAGE_ROUTE_PATH } from "@saint/shared/binaryTransfer";
import type { Terminal } from "@xterm/xterm";

import {
  collectComposerClipboardFiles,
  isPlainTextEmptyOrSingleLink,
  shouldProbeDesktopClipboardImage,
} from "~/hooks/useComposerDropzone";
import { readDesktopClipboardImageFile } from "~/lib/desktopClipboard";
import { resolveHostHttpUrl } from "~/lib/wsHttpUrl";

/** WebKitGTK may raise no `paste` for a clipboard with only a picture; see ComposerPromptEditor. */
const MISSING_PASTE_EVENT_MS = 180;
/** Typing waits this long at most to learn whether the clipboard holds a picture. */
const CLIPBOARD_LOOK_MS = 1_000;

export interface TerminalImageInput {
  /** True when a key press was taken: xterm must not see it. */
  readonly handleKey: (event: KeyboardEvent) => boolean;
  /** True when `data` is the Ctrl+V that is being sent on, which has its place in the queue. */
  readonly takeReplayedKey: (data: string) => boolean;
  readonly dispose: () => void;
}

/** The path as one word in double quotes, for POSIX shells as well as cmd and PowerShell. */
export function quoteTerminalPath(path: string): string {
  const isWindowsPath = /^(?:[A-Za-z]:[\\/]|\\\\)/u.test(path);
  return `"${isWindowsPath ? path : path.replace(/["\\$`]/gu, "\\$&")}"`;
}

function hasDesktopClipboard(): boolean {
  return typeof window.desktopBridge?.clipboard?.readImagePngDataUrl === "function";
}

function imagesOf(files: Iterable<File>): File[] {
  return Array.from(files).filter((file) => file.type.startsWith("image/"));
}

async function saveImage(hostId: HostId, threadId: string, image: File): Promise<string> {
  const readError = (image as { __saintDropReadError?: string }).__saintDropReadError;
  if (readError) throw new Error(readError);
  if (image.size > TERMINAL_IMAGE_MAX_BYTES) throw new Error("The picture is larger than 10 MB.");
  const route = `${TERMINAL_IMAGE_ROUTE_PATH}?${new URLSearchParams({ threadId })}`;
  const response = await fetch(resolveHostHttpUrl(hostId, route), {
    method: "POST",
    credentials: "include",
    body: image,
  });
  const saved = (await response.json().catch(() => null)) as {
    readonly path?: unknown;
    readonly error?: unknown;
  } | null;
  if (response.ok && typeof saved?.path === "string") return saved.path;
  if (typeof saved?.error === "string") throw new Error(saved.error);
  throw new Error(
    response.status === 404 || response.status === 405
      ? "Saint on this host is too old for pictures. Update it and try again."
      : `The picture could not be saved (status ${response.status}).`,
  );
}

export function attachTerminalImageInput(options: {
  readonly wrapper: HTMLElement;
  readonly terminal: Terminal;
  readonly hostId: HostId;
  readonly threadId: string;
  /** Keeps the place of a key in the order of what is typed; see TerminalInputQueue. */
  readonly reserveInput: () => (data: string) => void;
  readonly onError: (message: string) => void;
}): TerminalImageInput {
  const { wrapper, terminal } = options;
  let disposed = false;
  let lastPasteAt = -Infinity;
  let missingPasteTimer: number | null = null;
  let replayed: string | null = null;

  const insertImages = async (images: readonly File[]) => {
    for (const image of images) {
      try {
        const path = await saveImage(options.hostId, options.threadId, image);
        if (disposed) return;
        // Pasted, so that a program that knows pasted paths, such as an agent, sees a picture.
        terminal.paste(`${quoteTerminalPath(path)} `);
      } catch (error) {
        if (disposed) return;
        options.onError(error instanceof Error ? error.message : String(error));
      }
    }
  };

  const pasteFromDesktop = async (text: string) => {
    const image = await readDesktopClipboardImageFile();
    if (disposed) return;
    if (image) await insertImages([image]);
    else if (text.length > 0) terminal.paste(text);
  };

  const onPaste = (event: ClipboardEvent) => {
    lastPasteAt = performance.now();
    const data = event.clipboardData;
    if (!data) return;
    const text = data.getData("text/plain");
    if (!isPlainTextEmptyOrSingleLink(text)) return;
    const images = imagesOf(collectComposerClipboardFiles(data));
    const asksDesktop =
      images.length === 0 && hasDesktopClipboard() && shouldProbeDesktopClipboardImage(data);
    if (images.length === 0 && !asksDesktop) return;
    event.preventDefault();
    event.stopPropagation();
    void (images.length > 0 ? insertImages(images) : pasteFromDesktop(text));
  };

  const carriesImages = (transfer: DataTransfer | null): transfer is DataTransfer => {
    if (!transfer?.types.includes("Files")) return false;
    const items = Array.from(transfer.items);
    // Some web views name the files only when they are dropped.
    return items.length === 0 || items.some((item) => item.type.startsWith("image/"));
  };
  const onDragOver = (event: DragEvent) => {
    if (!carriesImages(event.dataTransfer)) return;
    event.preventDefault();
    event.stopPropagation();
    event.dataTransfer.dropEffect = "copy";
  };
  const onDrop = (event: DragEvent) => {
    if (!carriesImages(event.dataTransfer)) return;
    const images = imagesOf(event.dataTransfer.files);
    if (images.length === 0) return;
    event.preventDefault();
    event.stopPropagation();
    terminal.focus();
    void insertImages(images);
  };

  // Ctrl+V is a key of its own in a terminal: it goes on to the program unless the clipboard
  // holds a picture, and what is typed meanwhile stays behind it.
  const lookBeforeCtrlV = async (pressed: KeyboardEvent) => {
    const fill = options.reserveInput();
    const tooLong = new Promise<null>((resolve) => {
      window.setTimeout(() => resolve(null), CLIPBOARD_LOOK_MS);
    });
    const image = await Promise.race([readDesktopClipboardImageFile(), tooLong]);
    if (disposed) return;
    let key = "";
    if (!image && terminal.textarea) {
      replayed = "";
      const again = new KeyboardEvent("keydown", {
        key: pressed.key,
        code: pressed.code,
        ctrlKey: true,
        bubbles: true,
        cancelable: true,
      });
      // xterm reads the old key code, which not every web view takes from the constructor.
      Object.defineProperty(again, "keyCode", { value: pressed.keyCode });
      terminal.textarea.dispatchEvent(again);
      key = replayed;
      replayed = null;
    }
    fill(key);
    if (image) await insertImages([image]);
  };

  const handleKey = (event: KeyboardEvent): boolean => {
    if (
      replayed !== null ||
      event.type !== "keydown" ||
      event.key.toLowerCase() !== "v" ||
      !event.ctrlKey ||
      event.metaKey ||
      event.altKey ||
      !hasDesktopClipboard()
    ) {
      return false;
    }
    if (event.shiftKey) {
      const pressedAt = performance.now();
      if (missingPasteTimer !== null) window.clearTimeout(missingPasteTimer);
      missingPasteTimer = window.setTimeout(() => {
        missingPasteTimer = null;
        if (lastPasteAt < pressedAt) void pasteFromDesktop("");
      }, MISSING_PASTE_EVENT_MS);
      return false;
    }
    event.preventDefault();
    event.stopPropagation();
    if (!event.repeat) void lookBeforeCtrlV(event);
    return true;
  };

  wrapper.addEventListener("paste", onPaste, true);
  wrapper.addEventListener("dragenter", onDragOver);
  wrapper.addEventListener("dragover", onDragOver);
  wrapper.addEventListener("drop", onDrop);

  return {
    handleKey,
    takeReplayedKey: (data) => {
      if (replayed === null) return false;
      replayed += data;
      return true;
    },
    dispose: () => {
      disposed = true;
      if (missingPasteTimer !== null) window.clearTimeout(missingPasteTimer);
      wrapper.removeEventListener("paste", onPaste, true);
      wrapper.removeEventListener("dragenter", onDragOver);
      wrapper.removeEventListener("dragover", onDragOver);
      wrapper.removeEventListener("drop", onDrop);
    },
  };
}
