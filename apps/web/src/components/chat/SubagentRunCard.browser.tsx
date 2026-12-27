import "../../index.css";

import { MessageId, ThreadId, TurnId } from "@saint/contracts";
import { useRef, useSyncExternalStore, type ComponentProps } from "react";
import { page, userEvent } from "vitest/browser";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { cleanup, render } from "vitest-browser-react";

import { makeThread } from "../../storeTestFixtures";
import type { WorkLogEntry } from "../../session-logic";
import { SubagentRunCard } from "./SubagentRunCard";
import { SubagentRunningChip } from "./SubagentRunningChip";
import { SubagentThreadIntro } from "./SubagentThreadIntro";
import { MessagesTimeline, type MessagesTimelineController } from "./MessagesTimeline";
import {
  createSubagentRunVisibilityStore,
  SubagentRunContext,
  type SubagentRunContextValue,
} from "./subagentRunContext";

const parent = ThreadId.makeUnsafe("parent");
const outer = ThreadId.makeUnsafe("subagent:parent:outer");
const inner = ThreadId.makeUnsafe("subagent:parent:inner");
const launchedAt = "2026-10-10T00:00:00.000Z";
const entry: WorkLogEntry = {
  id: "subagent-run:launch",
  createdAt: launchedAt,
  turnId: TurnId.makeUnsafe("turn"),
  label: "Subagents",
  tone: "info",
  subagents: [
    {
      threadId: "outer",
      resolvedThreadId: outer,
      nickname: "Survey calc.py",
      rawStatus: "running",
    },
  ],
  subagentRun: {
    members: [
      { key: "outer", launchedAt, latestStep: null, outcome: null, failure: null, settledAt: null },
    ],
  },
};

function context(overrides: Partial<SubagentRunContextValue> = {}): SubagentRunContextValue {
  return {
    parentThreadId: parent,
    liveTurnId: entry.turnId ?? null,
    threads: [
      makeThread({
        id: outer,
        parentThreadId: parent,
        sourceThreadId: parent,
        createdAt: launchedAt,
      }),
      makeThread({
        id: inner,
        parentThreadId: parent,
        sourceThreadId: outer,
        subagentNickname: "Inner count",
        createdAt: launchedAt,
        session: { status: "running" } as SubagentRunContextValue["threads"][number]["session"],
      }),
    ],
    backgroundedProviderThreadIds: new Set(),
    taskEndByToolUseId: new Map(),
    visibility: null,
    onOpenThread: vi.fn(),
    onStop: vi.fn(),
    ...overrides,
  };
}

beforeEach(async () => {
  await page.viewport(1000, 700);
  vi.useFakeTimers({ toFake: ["Date"] });
  vi.setSystemTime(new Date("2026-10-10T00:00:12.000Z"));
});

afterEach(async () => {
  await cleanup();
  vi.useRealTimers();
});

it("keeps Stop visible, Message keyboard reachable, and nested controls collapsed until expanded", async () => {
  const value = context();
  const screen = await render(
    <div style={{ width: 850 }}>
      <SubagentRunContext.Provider value={value}>
        <SubagentRunCard workEntry={entry} />
      </SubagentRunContext.Provider>
    </div>,
  );
  const disclosure = screen.getByTestId("subagent-run-card").element().querySelector("button")!;
  expect(disclosure).toHaveAttribute("aria-expanded", "false");
  await expect.element(screen.getByRole("button", { name: "Stop all", exact: true })).toBeVisible();
  await userEvent.click(disclosure);
  await expect.element(screen.getByText("+1 nested")).toBeVisible();
  await expect.element(screen.getByRole("button", { name: "Stop Survey calc.py" })).toBeVisible();
  expect(
    screen
      .getByText("Inner count", { exact: true })
      .element()
      .closest('[aria-hidden="true"][inert]'),
  ).not.toBeNull();
  const message = screen.getByRole("button", { name: "Message", exact: true });
  expect(getComputedStyle(message.element()).opacity).toBe("0");
  screen.getByRole("button", { name: "Open Survey calc.py" }).element().focus();
  await userEvent.tab();
  await userEvent.tab();
  expect(document.activeElement).toBe(message.element());
  await vi.waitFor(() => expect(getComputedStyle(message.element()).opacity).toBe("1"));
  await userEvent.keyboard("{Enter}");
  expect(value.onOpenThread).toHaveBeenCalledWith(outer);
  await screen.getByRole("button", { name: "launched 1 subagent" }).click();
  await expect.element(screen.getByText("Inner count", { exact: true })).toBeVisible();
  expect(
    screen
      .getByText("Inner count", { exact: true })
      .element()
      .closest('[aria-hidden="true"][inert]'),
  ).toBeNull();
  await screen.getByRole("button", { name: "Stop Inner count" }).click();
  expect(value.onStop).toHaveBeenCalledWith(expect.objectContaining({ providerThreadId: "inner" }));
  await screen.getByRole("button", { name: "Stop all", exact: true }).click();
  expect(value.onStop).toHaveBeenCalledWith(expect.objectContaining({ providerThreadId: "outer" }));
});

it("reports card visibility in its scroll viewport and lets the running chip bring it back", async () => {
  const visibility = createSubagentRunVisibilityStore();
  const value = context({ visibility });
  function Harness() {
    const placements = useSyncExternalStore(visibility.subscribe, visibility.get, visibility.get);
    const placement = placements.get(entry.id);
    return (
      <div>
        <div
          data-chat-scroll-container="true"
          style={{ width: 850, height: 190, overflow: "auto" }}
        >
          <SubagentRunContext.Provider value={value}>
            <SubagentRunCard workEntry={entry} />
          </SubagentRunContext.Provider>
          <div style={{ height: 500 }} />
        </div>
        <SubagentRunningChip
          runningCount={2}
          direction={placement === "below" ? "below" : "above"}
          visible={placement === "above" || placement === "below"}
          onClick={() =>
            document.querySelector("[data-subagent-run-card]")?.scrollIntoView({ block: "nearest" })
          }
        />
      </div>
    );
  }
  const screen = await render(<Harness />);
  await vi.waitFor(() => expect(visibility.get().get(entry.id)).toBe("visible"));
  const viewport = screen.container.querySelector("[data-chat-scroll-container]")!;
  viewport.scrollTop = 400;
  await vi.waitFor(() => expect(visibility.get().get(entry.id)).toBe("above"));
  await screen.getByRole("button", { name: "2 subagents running, show them" }).click();
  await vi.waitFor(() => expect(visibility.get().get(entry.id)).toBe("visible"));
  expect(screen.container.querySelector('[data-testid="subagent-running-chip"]')).toHaveAttribute(
    "aria-hidden",
    "true",
  );
  await screen.unmount();
  expect(visibility.get().size).toBe(0);
});

it("does not invent a completed duration when the child's completion time is missing", async () => {
  const screen = await render(
    <SubagentThreadIntro
      subagent={{
        parentThreadId: parent,
        parentTitle: "Parallel checks",
        role: "general-purpose",
        modelLabel: "Haiku",
        provider: "claudeAgent",
        statusKind: "completed",
        startedAt: launchedAt,
        endedAt: null,
      }}
    />,
  );
  await expect.element(screen.getByText("Done", { exact: true })).toBeVisible();
  expect(screen.container.textContent).not.toContain("Done in");
});

function Timeline(props: Partial<ComponentProps<typeof MessagesTimeline>>) {
  return (
    <MessagesTimeline
      hasMessages
      isWorking={false}
      activeTurnInProgress={false}
      activeTurnStartedAt={null}
      timelineEntries={[]}
      turnDiffSummaryByAssistantMessageId={new Map()}
      onOpenTurnDiff={() => {}}
      onOpenThread={() => {}}
      revertTurnCountByUserMessageId={new Map()}
      onRevertUserMessage={() => {}}
      isRevertingCheckpoint={false}
      onImageExpand={() => {}}
      markdownCwd={undefined}
      resolvedTheme="light"
      timestampFormat="locale"
      workspaceRoot={undefined}
      {...props}
    />
  );
}

const brief = {
  id: MessageId.makeUnsafe("brief"),
  role: "user" as const,
  dispatchOrigin: "agent" as const,
  text: "Count the lines in calc.py.",
  createdAt: launchedAt,
  streaming: false,
};
const answer = {
  id: MessageId.makeUnsafe("answer"),
  role: "assistant" as const,
  text: "calc.py has 5 lines.",
  createdAt: "2026-10-10T00:00:08.000Z",
  completedAt: "2026-10-10T00:00:08.000Z",
  turnId: entry.turnId!,
  streaming: false,
};

it("groups adjacent launches in one compact card while preserving each controller target after parent completion", async () => {
  const second: WorkLogEntry = {
    ...entry,
    id: "subagent-run:second",
    subagents: [{ threadId: "second", nickname: "Second child", rawStatus: "running" }],
    subagentRun: {
      members: [
        {
          key: "second",
          launchedAt,
          latestStep: null,
          outcome: null,
          failure: null,
          settledAt: null,
        },
      ],
    },
  };
  const onNavigate = vi.fn();
  function Harness() {
    const controller = useRef<MessagesTimelineController | null>(null);
    return (
      <>
        <button onClick={() => controller.current?.scrollToWorkEntry(second.id)}>
          Show subagents
        </button>
        <div style={{ width: 850, height: 450 }}>
          <SubagentRunContext.Provider
            value={context({
              liveTurnId: null,
              backgroundedProviderThreadIds: new Set(["outer", "second"]),
            })}
          >
            <Timeline
              controllerRef={controller}
              onNavigate={onNavigate}
              timelineEntries={[
                { id: "brief", kind: "message", createdAt: brief.createdAt, message: brief },
                { id: entry.id, kind: "work", createdAt: "2026-10-10T00:00:01.000Z", entry },
                {
                  id: second.id,
                  kind: "work",
                  createdAt: "2026-10-10T00:00:02.000Z",
                  entry: second,
                },
                { id: "answer", kind: "message", createdAt: answer.createdAt, message: answer },
              ]}
            />
          </SubagentRunContext.Provider>
        </div>
      </>
    );
  }
  const screen = await render(<Harness />);
  await expect.element(screen.getByText(answer.text, { exact: true })).toBeVisible();
  expect(screen.container.querySelectorAll("[data-subagent-run-card]")).toHaveLength(1);
  const header = screen.getByTestId("subagent-run-card").element().querySelector("button")!;
  expect(header).toHaveAttribute("aria-expanded", "false");
  expect(header.textContent).toContain("2 subagents");
  const cardTarget = screen.getByTestId("subagent-run-card").element();
  const scroll = vi.spyOn(cardTarget, "scrollIntoView");
  await screen.getByRole("button", { name: "Show subagents" }).click();
  expect(scroll).toHaveBeenCalledWith({ block: "center", inline: "nearest", behavior: "smooth" });
  scroll.mockRestore();
  await vi.waitFor(() => {
    const card = screen.container.querySelector("[data-subagent-run-card]");
    expect(card).not.toBeNull();
    expect(card?.closest('[aria-hidden="true"]')).toBeNull();
  });
  expect(onNavigate).toHaveBeenCalled();
});

it("renders the child brief, parent link and delivery note together in the transcript", async () => {
  const onOpenThread = vi.fn();
  const subagent = {
    parentThreadId: parent,
    parentTitle: "Parallel checks",
    role: "general-purpose",
    modelLabel: "GPT-6-Luna",
    provider: "codex" as const,
    statusKind: "completed" as const,
    startedAt: launchedAt,
    endedAt: answer.completedAt,
  };
  const screen = await render(
    <div style={{ width: 850, height: 500 }}>
      <Timeline
        subagentThread={subagent}
        historyHeader={<SubagentThreadIntro subagent={subagent} onOpenThread={onOpenThread} />}
        timelineEntries={[
          { id: "brief", kind: "message", createdAt: brief.createdAt, message: brief },
          { id: "answer", kind: "message", createdAt: answer.createdAt, message: answer },
        ]}
      />
    </div>,
  );
  await expect.element(screen.getByText("Brief from", { exact: true })).toBeVisible();
  await expect
    .element(screen.getByText("Delivered to Parallel checks", { exact: true }))
    .toBeVisible();
  await screen.getByRole("button", { name: "Open parent thread Parallel checks" }).click();
  expect(onOpenThread).toHaveBeenCalledWith(parent);
});

it("centers a card far up a long transcript, past rows the list has not measured", async () => {
  const messages = Array.from({ length: 60 }, (_, index) => ({
    ...answer,
    id: MessageId.makeUnsafe(`m-${index}`),
    role: index % 2 === 0 ? ("user" as const) : ("assistant" as const),
    turnId: null,
    text: Array.from({ length: 1 + ((index * 7) % 23) }, (__, n) => `Paragraph ${n}.`).join("\n\n"),
  }));
  const rows = messages.map((message) => ({
    id: message.id as string,
    kind: "message" as const,
    createdAt: message.createdAt,
    message,
  }));
  function Harness() {
    const controller = useRef<MessagesTimelineController | null>(null);
    return (
      <>
        <button onClick={() => controller.current?.scrollToWorkEntry(entry.id)}>Show</button>
        <div data-testid="viewport" style={{ width: 390, height: 600 }}>
          <SubagentRunContext.Provider value={context({ liveTurnId: null })}>
            <Timeline
              controllerRef={controller}
              timelineEntries={[
                ...rows.slice(0, 12),
                { id: entry.id, kind: "work", createdAt: entry.createdAt, entry },
                ...rows.slice(12),
              ]}
            />
          </SubagentRunContext.Provider>
        </div>
      </>
    );
  }
  const screen = await render(<Harness />);
  await vi.waitFor(() => expect(screen.container.textContent).toContain("Paragraph 0."));
  await new Promise((resolve) => setTimeout(resolve, 500));
  expect(screen.container.querySelector("[data-subagent-run-card]")).toBeNull();
  await screen.getByRole("button", { name: "Show", exact: true }).click();
  await new Promise((resolve) => setTimeout(resolve, 1500));
  const viewport = screen.getByTestId("viewport").element().getBoundingClientRect();
  const card = screen.container.querySelector("[data-subagent-run-card]")!.getBoundingClientRect();
  const offset = card.top + card.height / 2 - (viewport.top + viewport.height / 2);
  expect(Math.abs(offset)).toBeLessThan(40);
});

it("says what a running subagent does while the card is folded", async () => {
  const value = context();
  const [running, ...others] = value.threads;
  const message = {
    id: MessageId.makeUnsafe("now"),
    role: "assistant" as const,
    text: "Reading the second file",
    createdAt: launchedAt,
    streaming: true,
  };
  const screen = await render(
    <div style={{ width: 470 }}>
      <SubagentRunContext.Provider
        value={{ ...value, threads: [{ ...running!, messages: [message] }, ...others] }}
      >
        <SubagentRunCard workEntry={entry} />
      </SubagentRunContext.Provider>
    </div>,
  );
  const disclosure = screen.getByTestId("subagent-run-card").element().querySelector("button")!;
  expect(disclosure).toHaveAttribute("aria-expanded", "false");
  await expect.element(screen.getByText("Reading the second file").first()).toBeVisible();
});

it.each([330, 470])("keeps the name and the state of a subagent apart at %i px", async (width) => {
  await page.viewport(390, 700);
  const screen = await render(
    <div style={{ width }}>
      <SubagentRunContext.Provider value={context()}>
        <SubagentRunCard workEntry={entry} />
      </SubagentRunContext.Provider>
    </div>,
  );
  await userEvent.click(screen.getByTestId("subagent-run-card").element().querySelector("button")!);
  const open = screen.getByRole("button", { name: "Open Survey calc.py" }).element();
  const [identity, state] = [...open.firstElementChild!.firstElementChild!.children].map(
    (element) => element.getBoundingClientRect(),
  );
  expect(identity!.bottom).toBeLessThanOrEqual(state!.top + 1);
  const stop = screen.getByRole("button", { name: "Stop Survey calc.py" }).element();
  expect(open.getBoundingClientRect().right).toBeLessThanOrEqual(
    stop.getBoundingClientRect().left + 1,
  );
});

it.each(["running", "failed", "stopped"] as const)(
  "does not call the last words of a %s subagent delivered",
  async (statusKind) => {
    const subagentThread = {
      parentThreadId: parent,
      parentTitle: "Parallel checks",
      role: null,
      modelLabel: null,
      provider: "claudeAgent" as const,
      statusKind,
      startedAt: launchedAt,
      endedAt: null,
    };
    const again = { ...brief, id: MessageId.makeUnsafe("again"), text: "Count again." };
    const later = { ...answer, id: MessageId.makeUnsafe("later"), text: "Counting." };
    const screen = await render(
      <div style={{ width: 850, height: 500 }}>
        <Timeline
          subagentThread={subagentThread}
          timelineEntries={[brief, answer, again, later].map((message) => ({
            id: message.id,
            kind: "message" as const,
            createdAt: message.createdAt,
            message: {
              ...message,
              turnId:
                message === answer
                  ? TurnId.makeUnsafe("t0")
                  : message === later
                    ? entry.turnId!
                    : null,
            },
          }))}
        />
      </div>,
    );
    await expect.element(screen.getByText("Counting.", { exact: true })).toBeVisible();
    // The answer to the first brief did go back.
    expect(
      screen.container.querySelectorAll('[data-testid="subagent-delivered-note"]'),
    ).toHaveLength(1);
  },
);

it.each([300, 380, 470, 560, 620, 700, 780, 900])(
  "keeps every part of a busy row apart at %i px, hovered or not",
  async (width) => {
    const value = context();
    const [running, ...others] = value.threads;
    const activity = (id: string, kind: string, payload: unknown) =>
      ({
        id,
        kind,
        payload,
        tone: kind.startsWith("tool") ? "tool" : "info",
        summary: "Command",
        turnId: entry.turnId,
        createdAt: launchedAt,
      }) as unknown as SubagentRunContextValue["threads"][number]["activities"][number];
    const busy = {
      ...running!,
      session: { status: "running" } as SubagentRunContextValue["threads"][number]["session"],
      activities: [
        activity("usage", "context-window.updated", { usedTokens: 147_900 }),
        activity("tool", "tool.started", {
          itemType: "command_execution",
          status: "inProgress",
          detail: "bunx vitest run src/components/EventRouter.browser.tsx --config vitest.browser",
          data: { command: "bunx vitest run src/components/EventRouter.browser.tsx" },
        }),
      ],
    };
    const name = "Port sidebar and kanban changes from upstream";
    const workEntry: WorkLogEntry = {
      ...entry,
      subagents: [
        {
          ...entry.subagents![0]!,
          nickname: name,
          role: "general-purpose",
          model: "claude-opus-5-6",
          effort: "high",
          background: true,
        },
      ],
    };
    const screen = await render(
      <div style={{ width }}>
        <SubagentRunContext.Provider
          value={{
            ...value,
            threads: [busy, ...others],
            backgroundedProviderThreadIds: new Set(["outer"]),
          }}
        >
          <SubagentRunCard workEntry={workEntry} />
        </SubagentRunContext.Provider>
      </div>,
    );
    await userEvent.click(
      screen.getByTestId("subagent-run-card").element().querySelector("button")!,
    );
    const row = screen.getByTestId("subagent-run-row").first().element().firstElementChild!;
    const check = () => {
      const open = row.querySelector<HTMLElement>("button")!;
      // Text nodes as they are painted, cut where a parent hides them.
      const texts: DOMRect[] = [];
      const walker = document.createTreeWalker(open, NodeFilter.SHOW_TEXT);
      while (walker.nextNode()) {
        const range = document.createRange();
        range.selectNodeContents(walker.currentNode);
        const box = range.getBoundingClientRect();
        let [left, right] = [box.left, box.right];
        for (
          let parentElement = walker.currentNode.parentElement;
          parentElement && parentElement !== open;
          parentElement = parentElement.parentElement
        ) {
          if (getComputedStyle(parentElement).overflowX === "visible") continue;
          const clip = parentElement.getBoundingClientRect();
          left = Math.max(left, clip.left);
          right = Math.min(right, clip.right);
        }
        if (right > left) texts.push(new DOMRect(left, box.top, right - left, box.height));
      }
      const controls = [...row.children]
        .slice(1)
        .map((element) => element.getBoundingClientRect())
        .filter((box) => box.width > 0);
      const boxes = [...texts, ...controls];
      const overlaps = boxes.flatMap((a, i) =>
        boxes
          .slice(i + 1)
          .filter(
            (b) =>
              Math.min(a.right, b.right) - Math.max(a.left, b.left) > 1 &&
              Math.min(a.bottom, b.bottom) - Math.max(a.top, b.top) > 4,
          )
          .map((b) => [a.toJSON(), b.toJSON()]),
      );
      expect(overlaps).toEqual([]);
      const edge = row.getBoundingClientRect().right;
      expect(Math.max(...boxes.map((box) => box.right))).toBeLessThanOrEqual(edge + 1);
    };
    check();
    await userEvent.hover(row);
    await new Promise((resolve) => setTimeout(resolve, 250));
    check();
    if (width >= 380) {
      const label = screen.getByText(name, { exact: true }).first().element();
      // Fonts on Linux are wider, which leaves the name about 10 px less than on Windows.
      expect(label.clientWidth).toBeGreaterThanOrEqual(
        Math.min(label.scrollWidth, width < 470 ? 120 : 165),
      );
    }
  },
);
