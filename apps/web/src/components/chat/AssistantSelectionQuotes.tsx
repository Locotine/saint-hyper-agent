// FILE: AssistantSelectionQuotes.tsx
// Purpose: The text a sent message replies to, quoted above its bubble. A long quote shows its
//          first lines and opens in full on click.
// Layer: Chat transcript presentation
// Exports: AssistantSelectionQuotes

import { useState } from "react";

import { cn } from "~/lib/utils";
import { type ChatAssistantSelectionAttachment } from "../../types";

function SelectionQuote({ text }: { text: string }) {
  const [expanded, setExpanded] = useState(false);
  return (
    <button
      type="button"
      aria-expanded={expanded}
      aria-label={`Quoted text: ${text}`}
      className="max-w-full cursor-pointer border-l-2 border-muted-foreground/40 pl-2.5 text-left text-ui-sm leading-relaxed text-muted-foreground hover:text-foreground"
      onClick={() => {
        // Selecting part of the quote is not a click on it.
        if (window.getSelection()?.isCollapsed !== false) setExpanded((current) => !current);
      }}
    >
      <span
        className={cn("select-text whitespace-pre-wrap break-words", !expanded && "line-clamp-3")}
      >
        {text}
      </span>
    </button>
  );
}

export function AssistantSelectionQuotes(props: {
  selections: ReadonlyArray<Pick<ChatAssistantSelectionAttachment, "id" | "text">>;
}) {
  if (props.selections.length === 0) return null;
  return (
    <div className="mb-1 flex max-w-full flex-col items-end gap-1.5 self-end">
      {props.selections.map((selection) => (
        <SelectionQuote key={selection.id} text={selection.text} />
      ))}
    </div>
  );
}
