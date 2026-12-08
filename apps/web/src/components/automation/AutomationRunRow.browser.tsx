import "../../index.css";

import {
  AutomationId,
  AutomationRunId,
  CommandId,
  MessageId,
  ProjectId,
  ThreadId,
  type AutomationRun,
} from "@saint/contracts";
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, render } from "vitest-browser-react";

import { AutomationRunRow } from "./AutomationRunRow";

const baseRun: AutomationRun = {
  id: AutomationRunId.makeUnsafe("run-1"),
  automationId: AutomationId.makeUnsafe("automation-1"),
  projectId: ProjectId.makeUnsafe("project-1"),
  threadId: null,
  turnId: null,
  trigger: { type: "scheduled" },
  status: "failed",
  scheduledFor: "2026-06-19T10:30:00.000Z",
  claimedBy: null,
  claimedAt: null,
  leaseExpiresAt: null,
  startedAt: "2026-06-19T10:30:00.000Z",
  finishedAt: "2026-06-19T10:30:01.000Z",
  threadCreateCommandId: CommandId.makeUnsafe("cmd-thread-create"),
  turnStartCommandId: CommandId.makeUnsafe("cmd-turn-start"),
  messageId: MessageId.makeUnsafe("message-1"),
  error:
    "Failed to create automation worktree: git worktree add failed: fatal: invalid reference: HEAD",
  result: {
    outcome: "needs-attention",
    summary:
      "Failed to create automation worktree: git worktree add failed: fatal: invalid reference: HEAD",
    unread: true,
    archivedAt: null,
  },
  permissionSnapshot: {
    provider: "codex",
    modelSelection: { provider: "codex", model: "gpt-5-codex" },
    runtimeMode: "approval-required",
    interactionMode: "default",
    worktreeMode: "worktree",
    allowedCapabilities: ["send-turn"],
    createdAt: "2026-06-19T10:30:00.000Z",
  },
  createdAt: "2026-06-19T10:30:00.000Z",
  updatedAt: "2026-06-19T10:30:01.000Z",
};

function makeRun(overrides: Partial<AutomationRun>): AutomationRun {
  return { ...baseRun, ...overrides };
}

afterEach(async () => {
  await cleanup();
});

describe("Automation RunRow", () => {
  it("expands error details inline instead of navigating when no thread was created", async () => {
    const onOpen = vi.fn();
    const screen = await render(
      <AutomationRunRow
        run={makeRun({ threadId: null })}
        threadAvailable={false}
        onOpen={onOpen}
        onCancel={vi.fn()}
        onMarkRead={vi.fn()}
        onArchive={vi.fn()}
      />,
    );

    const row = screen.getByRole("button", { name: /Failed/ });
    await expect.element(row).toHaveAttribute("aria-expanded", "false");

    await row.click();
    await expect.element(screen.getByText(/No thread was created for this run\./)).toBeVisible();
    await expect
      .element(
        screen.getByText(
          "Failed to create automation worktree: git worktree add failed: fatal: invalid reference: HEAD",
          { exact: true },
        ),
      )
      .toBeVisible();
    await expect.element(row).toHaveAttribute("aria-expanded", "true");
    expect(onOpen).not.toHaveBeenCalled();

    await row.click();
    await expect.element(row).toHaveAttribute("aria-expanded", "false");
  });

  it("expands error details inline for legacy runs with a phantom threadId that does not exist", async () => {
    const onOpen = vi.fn();
    const screen = await render(
      <AutomationRunRow
        run={makeRun({
          threadId: ThreadId.makeUnsafe("automation:phantom:thread"),
          error: "Automation local checkout fallback requires an explicit acknowledgement.",
          result: {
            outcome: "needs-attention",
            summary: "Automation local checkout fallback requires an explicit acknowledgement.",
            unread: true,
            archivedAt: null,
          },
        })}
        threadAvailable={false}
        defaultExpanded
        onOpen={onOpen}
        onCancel={vi.fn()}
        onMarkRead={vi.fn()}
        onArchive={vi.fn()}
      />,
    );

    const row = screen.getByRole("button", { name: /Failed/ });
    await expect.element(row).toHaveAttribute("aria-expanded", "true");
    await expect
      .element(screen.getByText(/This run's thread is no longer available\./))
      .toBeVisible();
    await expect
      .element(
        screen.getByText(
          "Automation local checkout fallback requires an explicit acknowledgement.",
          { exact: true },
        ),
      )
      .toBeVisible();
    expect(onOpen).not.toHaveBeenCalled();
  });

  it("auto-expands when a live running row transitions into a threadless failure", async () => {
    const onOpen = vi.fn();
    const runningRun = makeRun({
      status: "running",
      threadId: ThreadId.makeUnsafe("automation:planned:thread"),
      error: null,
      result: null,
      finishedAt: null,
    });
    const screen = await render(
      <AutomationRunRow
        run={runningRun}
        threadAvailable={false}
        defaultExpanded={false}
        onOpen={onOpen}
        onCancel={vi.fn()}
        onMarkRead={vi.fn()}
        onArchive={vi.fn()}
      />,
    );

    const runningRow = screen.getByRole("button", { name: /Running/ });
    await expect.element(runningRow).toHaveAttribute("aria-expanded", "false");

    await screen.rerender(
      <AutomationRunRow
        run={makeRun({ threadId: null })}
        threadAvailable={false}
        defaultExpanded
        onOpen={onOpen}
        onCancel={vi.fn()}
        onMarkRead={vi.fn()}
        onArchive={vi.fn()}
      />,
    );

    const failedRow = screen.getByRole("button", { name: /Failed/ });
    await expect.element(failedRow).toHaveAttribute("aria-expanded", "true");
    await expect.element(screen.getByText(/No thread was created for this run\./)).toBeVisible();
    expect(onOpen).not.toHaveBeenCalled();
  });

  it("opens the run thread when the thread exists in the store", async () => {
    const onOpen = vi.fn();
    const existingThreadId = ThreadId.makeUnsafe("automation:real:thread");
    const screen = await render(
      <AutomationRunRow
        run={makeRun({
          status: "succeeded",
          threadId: existingThreadId,
          error: null,
          result: {
            outcome: "no-findings",
            summary: "Everything looks good.",
            unread: false,
            archivedAt: null,
          },
        })}
        threadAvailable
        onOpen={onOpen}
        onCancel={vi.fn()}
        onMarkRead={vi.fn()}
        onArchive={vi.fn()}
      />,
    );

    const row = screen.getByRole("button", { name: /Completed/ });
    expect(row.element().getAttribute("aria-expanded")).toBeNull();
    await row.click();
    expect(onOpen).toHaveBeenCalledExactlyOnceWith(existingThreadId);
  });
});
