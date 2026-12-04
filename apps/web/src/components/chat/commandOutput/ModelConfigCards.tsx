// FILE: ModelConfigCards.tsx
// Purpose: Small command cards: `/model` (current model with a Change model button that
//          opens Saint's model picker), `/config` (a key/value table folded after a few
//          rows), `/help` (Saint-handled commands) and the compact hint for commands that
//          exist only in a provider's terminal ("/status isn't available…"), which offers
//          Saint's own Status dialog instead.
// Layer: Chat transcript component

import { useContext, type ReactNode } from "react";

import type { ConfigRow } from "~/lib/commandOutput";

import { Button } from "../../ui/button";
import { CommandOutputContext } from "./commandOutputContext";
import {
  CardSection,
  Chip,
  CollapsibleRows,
  CommandCard,
  HandledInAppNote,
  HintRow,
  RawTextDisclosure,
  renderCommandText,
} from "./primitives";

const CONFIG_VISIBLE_ROWS = 5;

function ChangeModelButton() {
  const thread = useContext(CommandOutputContext);
  if (!thread?.onOpenModelPicker) return null;
  return (
    <Button type="button" size="xs" variant="outline" onClick={thread.onOpenModelPicker}>
      Change model
    </Button>
  );
}

export function ModelCardView({
  model,
  qualifier,
  options,
  current,
  handledCommand,
  rawText,
}: {
  model: string | null;
  /** "default", "effort high", … shown muted after the model name. */
  qualifier?: string | null;
  options?: ReadonlyArray<string>;
  /** Option matching the current model, highlighted among `options`. */
  current?: string | null;
  handledCommand?: string | null;
  rawText?: string | null;
}) {
  return (
    <div className="my-1 space-y-2">
      <CommandCard ariaLabel="Model" title="Model">
        <CardSection>
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span className="min-w-0 text-ui">
              <span className="font-semibold text-foreground">{model ?? "Unknown model"}</span>
              {qualifier ? <span className="text-muted-foreground"> ({qualifier})</span> : null}
            </span>
            <ChangeModelButton />
          </div>
          {options && options.length > 0 ? (
            <div className="flex flex-wrap gap-1.5">
              {options.map((option) => (
                <Chip key={option} muted={option !== current}>
                  {option}
                </Chip>
              ))}
            </div>
          ) : null}
        </CardSection>
      </CommandCard>
      {handledCommand ? <HandledInAppNote command={handledCommand} quota={false} /> : null}
      {rawText ? <RawTextDisclosure text={rawText} /> : null}
    </div>
  );
}

export function ConfigCardView({
  rows,
  caption,
  handledCommand,
  rawText,
}: {
  rows: ReadonlyArray<ConfigRow>;
  caption?: ReactNode;
  handledCommand?: string | null;
  rawText?: string | null;
}) {
  return (
    <div className="my-1 space-y-2">
      <CommandCard ariaLabel="Config" title="Config" subtitle={caption}>
        <CardSection>
          <CollapsibleRows
            rows={rows}
            visibleCount={CONFIG_VISIBLE_ROWS}
            className="divide-y divide-[color:var(--color-border)]"
            renderRow={(row) => (
              <div
                key={row.key}
                className="grid grid-cols-[minmax(0,1fr)_minmax(0,1fr)] gap-3 py-1 text-ui-sm"
              >
                <span className="truncate font-mono text-muted-foreground">{row.key}</span>
                <span className="min-w-0 break-words text-foreground">{row.value || "—"}</span>
              </div>
            )}
          />
        </CardSection>
      </CommandCard>
      {handledCommand ? <HandledInAppNote command={handledCommand} quota={false} /> : null}
      {rawText ? <RawTextDisclosure text={rawText} /> : null}
    </div>
  );
}

export function HelpCardView({
  commands,
  handledCommand,
}: {
  commands: ReadonlyArray<{ name: string; description: string }>;
  handledCommand?: string | null;
}) {
  return (
    <div className="my-1 space-y-2">
      <CommandCard ariaLabel="Commands" title="Commands Saint handles in the app">
        <CardSection>
          <div className="divide-y divide-[color:var(--color-border)]">
            {commands.map((command) => (
              <div
                key={command.name}
                className="grid grid-cols-[6rem_minmax(0,1fr)] gap-3 py-1 text-ui-sm"
              >
                <span>{renderCommandText(`/${command.name}`)}</span>
                <span className="text-foreground">{command.description}</span>
              </div>
            ))}
          </div>
        </CardSection>
      </CommandCard>
      {handledCommand ? <HandledInAppNote command={handledCommand} quota={false} /> : null}
    </div>
  );
}

/** "/status isn't available in this environment." as a compact hint row. */
export function UnavailableCommandHint({ command }: { command: string }) {
  const thread = useContext(CommandOutputContext);
  return (
    <div className="my-1">
      <HintRow
        action={
          thread?.onOpenStatus ? (
            <Button type="button" size="xs" variant="outline" onClick={thread.onOpenStatus}>
              Open Saint Status
            </Button>
          ) : null
        }
      >
        {renderCommandText(`/${command}`)} only works in the provider's terminal.
      </HintRow>
    </div>
  );
}
