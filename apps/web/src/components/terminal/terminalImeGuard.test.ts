// FILE: terminalImeGuard.test.ts
// Purpose: Covers WebKitGTK + fcitx5/ibus Preedit IME composition ordering and deduplication.
// Layer: Web terminal unit tests

import { describe, expect, it } from "vitest";

import { createTerminalImeGuard } from "./terminalImeGuard";

function makeGuard() {
  let clock = 1_000;
  const committed: string[] = [];
  let textareaResets = 0;
  const pendingTimers: Array<{ fn: () => void; cancelled: boolean }> = [];
  const guard = createTerminalImeGuard({
    onCommit: (data) => committed.push(data),
    resetTextarea: () => {
      textareaResets += 1;
    },
    now: () => clock,
    schedule: (fn) => {
      const entry = { fn, cancelled: false };
      pendingTimers.push(entry);
      return () => {
        entry.cancelled = true;
      };
    },
  });
  const advance = (ms: number) => {
    clock += ms;
  };
  const flushTimers = () => {
    for (const entry of pendingTimers.splice(0)) {
      if (!entry.cancelled) entry.fn();
    }
  };
  return { guard, committed, advance, flushTimers, textareaResets: () => textareaResets };
}

describe("createTerminalImeGuard", () => {
  it("commits Preedit text synchronously before trailing Space/Enter and drops xterm stale flush", () => {
    const { guard, committed, flushTimers } = makeGuard();

    guard.handleCompositionStart();
    expect(guard.isComposing()).toBe(true);
    expect(guard.shouldSuppressInputEvent({ inputType: "insertText", data: "g" })).toBe(true);

    // fcitx5-lotus commits "git" right before WebKitGTK fires keydown(Space).
    guard.handleCompositionEnd("git");
    expect(guard.isComposing()).toBe(false);
    expect(committed).toEqual(["git"]);

    // Trailing Space keydown must pass through when the IME did not include a space.
    expect(guard.shouldSuppressKeyDown({ key: " ", keyCode: 32 })).toBe(false);
    // xterm's `_finalizeComposition(false)` fires with a stale truncated prefix ("gi"): suppressed.
    expect(guard.filterOnData("gi")).toBeNull();
    // xterm then emits the actual Space key: passes through in exact order ("git" then " ").
    expect(guard.filterOnData(" ")).toBe(" ");
    flushTimers();
  });

  it("suppresses xterm's delayed setTimeout flush and WebKitGTK duplicate insertText input", () => {
    const { guard, committed, advance, flushTimers } = makeGuard();

    guard.handleCompositionStart();
    guard.handleCompositionEnd("tiếng");
    expect(committed).toEqual(["tiếng"]);

    // WebKitGTK duplicate `input` (`insertText`) right after compositionend is suppressed.
    advance(5);
    expect(guard.shouldSuppressInputEvent({ inputType: "insertText", data: "tiếng" })).toBe(true);

    // xterm's delayed `_finalizeComposition(true)` flush is suppressed once.
    expect(guard.filterOnData("tiếng")).toBeNull();
    flushTimers();

    // Subsequent ordinary typing of the same text passes through cleanly.
    advance(50);
    expect(guard.shouldSuppressKeyDown({ key: "t", keyCode: 84 })).toBe(false);
    expect(guard.shouldSuppressInputEvent({ inputType: "insertText", data: "t" })).toBe(false);
    expect(guard.filterOnData("t")).toBe("t");
  });

  it("deduplicates a WebKitGTK-leaked Space keydown when the IME already committed a trailing space", () => {
    const { guard, committed, advance, flushTimers } = makeGuard();

    guard.handleCompositionStart();
    guard.handleCompositionEnd("git\u00a0");
    // NBSP is normalized to ASCII space on commit.
    expect(committed).toEqual(["git "]);

    // Leaked Space keydown within 25ms of trailing-space commit is suppressed.
    advance(5);
    expect(guard.shouldSuppressKeyDown({ key: " ", keyCode: 32 })).toBe(true);
    // xterm's delayed flush is still suppressed.
    expect(guard.filterOnData("git\u00a0")).toBeNull();
    flushTimers();

    // A later intentional Space from the user passes through.
    advance(40);
    expect(guard.shouldSuppressKeyDown({ key: " ", keyCode: 32 })).toBe(false);
    expect(guard.filterOnData(" ")).toBe(" ");
  });

  it("does not swallow an intentional Enter after committing the final word", () => {
    const { guard, committed, flushTimers } = makeGuard();

    guard.handleCompositionStart();
    guard.handleCompositionEnd("pull");
    expect(committed).toEqual(["pull"]);

    expect(guard.shouldSuppressKeyDown({ key: "Enter", keyCode: 13 })).toBe(false);
    expect(guard.filterOnData("pull")).toBeNull();
    expect(guard.filterOnData("\r")).toBe("\r");
    flushTimers();
  });

  it("does not emit anything on cancelled empty compositionend", () => {
    const { guard, committed } = makeGuard();

    guard.handleCompositionStart();
    guard.handleCompositionEnd("");
    expect(committed).toEqual([]);
    expect(guard.isComposing()).toBe(false);
  });

  it("sends Uinput-mode replacement text itself, after the IME Backspace, without xterm diffing", () => {
    const { guard, committed } = makeGuard();
    const sent: string[] = [];
    // fcitx5-lotus Uinput (Smooth): "a" then "s" -> fake Backspace via uinput, then commit "á".
    // xterm sends the Backspace keydown as DEL through onData.
    const del = guard.filterOnData("\u007f");
    if (del !== null) sent.push(del);
    // keydown 229 passes through the guard (the runtime keeps xterm from diffing the textarea).
    expect(guard.shouldSuppressKeyDown({ key: "Process", keyCode: 229 })).toBe(false);
    expect(guard.handleInputEvent({ inputType: "insertText", data: "á" })).toBe("handled");
    sent.push(...committed);
    expect(sent).toEqual(["\u007f", "á"]);
  });

  it("handles every Uinput commit even when the same text repeats (no textarea diff)", () => {
    const { guard, committed } = makeGuard();
    for (const data of ["t", "i", "ế", "n", "g", " ", "v", "i", "ệ", "t"]) {
      expect(guard.handleInputEvent({ inputType: "insertText", data })).toBe("handled");
    }
    expect(committed.join("")).toBe("tiếng việt");
  });

  it("composes decomposed IME commits (NFC) so one Backspace removes one letter", () => {
    const { guard, committed } = makeGuard();
    // "ệ" as e + combining circumflex + combining dot below.
    expect(guard.handleInputEvent({ inputType: "insertText", data: "e\u0302\u0323" })).toBe(
      "handled",
    );
    guard.handleCompositionStart();
    guard.handleCompositionEnd("Vie\u0323\u0302t");
    expect(committed).toEqual(["ệ", "Việt"]);
  });

  it("sends a Backspace for IME delete-surrounding outside a composition", () => {
    const { guard, committed } = makeGuard();
    expect(guard.handleInputEvent({ inputType: "deleteContentBackward" })).toBe("handled");
    expect(committed).toEqual(["\u007f"]);
  });

  it("leaves preedit input to xterm's composition tracking", () => {
    const { guard, committed } = makeGuard();
    guard.handleCompositionStart();
    expect(guard.handleInputEvent({ inputType: "insertText", data: "v" })).toBe("suppress");
    expect(guard.handleInputEvent({ inputType: "insertReplacementText", data: "việ" })).toBe(
      "pass",
    );
    expect(guard.handleInputEvent({ inputType: "deleteContentBackward" })).toBe("pass");
    expect(committed).toEqual([]);
  });

  it("does not send a word twice when a new composition starts right after a commit", () => {
    const { guard, committed, flushTimers, textareaResets } = makeGuard();

    guard.handleCompositionStart();
    guard.handleCompositionEnd("tiếng");
    // The next preedit starts within the same keystroke, before xterm's delayed flush runs.
    guard.handleCompositionStart();
    // xterm's flush now sends substring(start, newStart) == the previous commit: drop it.
    expect(guard.filterOnData("tiếng")).toBeNull();
    // The textarea is not emptied while the new composition is active.
    flushTimers();
    expect(textareaResets()).toBe(0);

    guard.handleCompositionEnd("việt");
    flushTimers();
    expect(committed).toEqual(["tiếng", "việt"]);
    expect(textareaResets()).toBe(1);
  });

  it("drops the WebKit duplicate insertText after a commit without sending it again", () => {
    const { guard, committed, advance } = makeGuard();
    guard.handleCompositionStart();
    guard.handleCompositionEnd("được");
    advance(5);
    expect(guard.handleInputEvent({ inputType: "insertText", data: "được" })).toBe("suppress");
    advance(100);
    expect(guard.handleInputEvent({ inputType: "insertText", data: "được" })).toBe("handled");
    expect(committed).toEqual(["được", "được"]);
  });

  it("does not resend a Space xterm already sent from its keydown/keypress", () => {
    const { guard, committed } = makeGuard();
    // fcitx5 passes Space through as a real keydown (xterm sends " "), WebKitGTK still fires
    // insertText " " for it.
    expect(guard.shouldSuppressKeyDown({ key: " ", keyCode: 32 })).toBe(false);
    expect(guard.handleInputEvent({ inputType: "insertText", data: " " })).toBe("suppress");
    // A later IME insertText of the same text is still sent.
    expect(guard.handleInputEvent({ inputType: "insertText", data: " " })).toBe("handled");
    // 229 keydowns never mark a key as xterm-handled.
    expect(guard.shouldSuppressKeyDown({ key: "Process", keyCode: 229 })).toBe(false);
    expect(guard.handleInputEvent({ inputType: "insertText", data: " " })).toBe("handled");
    expect(committed).toEqual([" ", " "]);
  });
});
