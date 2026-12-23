// FILE: chatSelectionCopy.ts
// Purpose: Copying a passage of the chat keeps the full address of its link chips. A chip shows
//          a short label ("owner/repo#9"), which nobody can open and the composer cannot turn
//          back into a chip.
// Layer: Web UI helpers
// Exports: LINK_CHIP_URL_ATTRIBUTE, copyChatSelectionWithLinks

import type { ClipboardEvent } from "react";

/** Set on every link chip in the chat, with the address it stands for. */
export const LINK_CHIP_URL_ATTRIBUTE = "data-link-chip-url";

function countOccurrences(text: string, part: string): number {
  return part.length === 0 ? 0 : text.split(part).length - 1;
}

function nthIndexOf(text: string, part: string, nth: number): number {
  let index = text.indexOf(part);
  for (let seen = 0; seen < nth && index !== -1; seen += 1) {
    index = text.indexOf(part, index + part.length);
  }
  return index;
}

/** Chips that the range covers from their first to their last letter, in document order. */
function coveredChips(range: Range): Element[] {
  const root = range.commonAncestorContainer;
  const element = root instanceof Element ? root : root.parentElement;
  return [...(element?.querySelectorAll(`[${LINK_CHIP_URL_ATTRIBUTE}]`) ?? [])].filter((chip) => {
    if (!range.intersectsNode(chip)) return false;
    const covered = document.createRange();
    covered.selectNodeContents(chip);
    if (range.compareBoundaryPoints(Range.START_TO_START, covered) > 0) {
      covered.setStart(range.startContainer, range.startOffset);
    }
    if (range.compareBoundaryPoints(Range.END_TO_END, covered) < 0) {
      covered.setEnd(range.endContainer, range.endOffset);
    }
    return covered.toString() === chip.textContent;
  });
}

function copiedHtml(range: Range): string {
  const holder = document.createElement("div");
  holder.append(range.cloneContents());
  for (const chip of holder.querySelectorAll(`[${LINK_CHIP_URL_ATTRIBUTE}]`)) {
    const link = document.createElement("a");
    link.href = chip.getAttribute(LINK_CHIP_URL_ATTRIBUTE) ?? "";
    link.textContent = chip.textContent;
    chip.replaceWith(link);
  }
  return holder.innerHTML;
}

export function copyChatSelectionWithLinks(event: ClipboardEvent): void {
  const selection = window.getSelection();
  if (event.defaultPrevented || !selection || selection.rangeCount === 0) return;
  // A copy from a text field inside the chat has nothing to do with the selected passage.
  if (event.target instanceof Element && event.target.closest("input, textarea, [contenteditable]"))
    return;
  const range = selection.getRangeAt(0);
  const chips = coveredChips(range);
  if (chips.length === 0) return;

  // Only the browser knows where the lines of a selection break, so its text is kept and each
  // label in it is replaced, from the last chip to the first.
  let text = selection.toString();
  for (const chip of chips.toReversed()) {
    const label = chip.textContent ?? "";
    const before = document.createRange();
    before.setStart(range.startContainer, range.startOffset);
    before.setEndBefore(chip);
    const index = nthIndexOf(text, label, countOccurrences(before.toString(), label));
    if (index === -1) continue;
    const url = chip.getAttribute(LINK_CHIP_URL_ATTRIBUTE) ?? label;
    text = text.slice(0, index) + url + text.slice(index + label.length);
  }
  event.clipboardData.setData("text/plain", text);
  event.clipboardData.setData("text/html", copiedHtml(range));
  event.preventDefault();
}
