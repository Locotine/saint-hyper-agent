// FILE: ChatMarkdown.copyChips.browser.tsx
// Purpose: Guards that a selection across inline chips in the chat keeps the chips' words.
// Layer: Web chat browser tests

import "../index.css";

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, expect, it } from "vitest";
import { cleanup, render } from "vitest-browser-react";

import ChatMarkdown from "./ChatMarkdown";
import { InlineAgentChip } from "./chat/InlineAgentChip";
import { TerminalContextInlineChip } from "./chat/TerminalContextInlineChip";
import { copyChatSelectionWithLinks } from "~/lib/chatSelectionCopy";
import { InlineLinkChip } from "./InlineLinkChip";

afterEach(cleanup);

function selectedText(element: Element): string {
  const selection = window.getSelection()!;
  selection.selectAllChildren(element);
  return selection.toString().replaceAll("\u00a0", " ").trim();
}

function markdown(props: Partial<React.ComponentProps<typeof ChatMarkdown>> & { text: string }) {
  return render(
    <QueryClientProvider client={new QueryClient()}>
      <ChatMarkdown cwd="/repo" isStreaming={false} {...props} />
    </QueryClientProvider>,
  );
}

it("copies the chips of a sent message on the line they stand in", async () => {
  const { container } = await markdown({
    variant: "user",
    text: "Run /verify on @src/main.rs and see https://example.com/docs now",
  });
  expect(selectedText(container)).toBe("Run Verify on main.rs and see example.com/docs now");
});

it("copies the full address of link chips, also when their short label stands beside them", async () => {
  const { container } = await render(
    <div onCopy={copyChatSelectionWithLinks}>
      <p>
        not a/b#9 but <InlineLinkChip url="https://github.com/a/b/pull/9" interactive />
      </p>
      <p>
        and <InlineLinkChip url="https://example.com/docs" interactive /> now
      </p>
    </div>,
  );
  const copy = (range: Range) => {
    const selection = window.getSelection()!;
    selection.removeAllRanges();
    selection.addRange(range);
    const event = new ClipboardEvent("copy", {
      bubbles: true,
      cancelable: true,
      clipboardData: new DataTransfer(),
    });
    container.querySelector("p")!.dispatchEvent(event);
    return event;
  };
  const all = document.createRange();
  all.selectNodeContents(container.firstElementChild!);
  const event = copy(all);
  const text = event.clipboardData!.getData("text/plain").replaceAll("\u00a0", " ");
  expect(text.split(/\n+/).filter(Boolean)).toEqual([
    "not a/b#9 but https://github.com/a/b/pull/9",
    "and https://example.com/docs now",
  ]);
  expect(event.clipboardData!.getData("text/html")).toContain(
    '<a href="https://github.com/a/b/pull/9">a/b#9</a>',
  );

  // A part of a label stays what was selected.
  const label = [...container.querySelectorAll("button")][1]!;
  const part = document.createRange();
  part.setStart(label.lastChild!.firstChild ?? label.lastChild!, 0);
  part.setEnd(label.lastChild!.firstChild ?? label.lastChild!, 7);
  expect(copy(part).defaultPrevented).toBe(false);
});

it("copies agent and terminal chips without a line break around them", async () => {
  const { container } = await render(
    <p>
      ask <InlineAgentChip alias="opus" color="amber" /> about{" "}
      <TerminalContextInlineChip label="Terminal 1" tooltipText="ok" selectable /> now
    </p>,
  );
  expect(selectedText(container)).toBe("ask @opus about Terminal 1 now");
  // WebKit breaks the line at a flex box, Chromium does not.
  for (const chip of container.querySelectorAll("p > span")) {
    expect(getComputedStyle(chip).display).toBe("inline-block");
  }
});

it("copies the file chips of an answer", async () => {
  const { container } = await markdown({
    text: "Changed [main.rs](file:///repo/src/main.rs) and `src/lib.rs` today.",
  });
  expect(selectedText(container)).toBe("Changed main.rs and src/lib.rs today.");
});

it("keeps composer chips one unselectable token", async () => {
  const { container } = await render(
    <p>
      a <InlineLinkChip url="https://example.com/docs" />{" "}
      <TerminalContextInlineChip label="Terminal 1" tooltipText="ok" /> b
    </p>,
  );
  expect(selectedText(container)).not.toMatch(/example|Terminal/);
});
