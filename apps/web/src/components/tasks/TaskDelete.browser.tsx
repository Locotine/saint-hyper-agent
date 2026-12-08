import { TodoId, type Todo } from "@saint/contracts";
import { page } from "vitest/browser";
import { expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import "../../index.css";
import { TaskCardSurface, useTaskSelection } from "./TaskCardSurface";
import { TaskListItem } from "./TaskListItem";
import type { TaskRowModel } from "./tasks.logic";

vi.mock("./TaskHandOff", () => ({
  TaskHandOff: () => null,
}));
vi.mock("./useOpenChat", () => ({
  useOpenChat: () => vi.fn(),
}));
vi.mock("./useTaskProjects", () => ({
  useTaskProjects: () => ({
    projectNameById: new Map(),
    projectCwdById: new Map(),
    projectOptions: [],
  }),
}));

function makeRow(id: string, title: string): TaskRowModel {
  const todo: Todo = {
    id: TodoId.makeUnsafe(id),
    title,
    notes: "",
    priority: "none",
    projectId: null,
    dueDate: null,
    threadId: null,
    delegationBaseTurnId: null,
    linkedAt: null,
    completedAt: null,
    createdAt: "2026-01-01T00:00:00.000Z",
    updatedAt: "2026-01-01T00:00:00.000Z",
  };
  return {
    todo,
    thread: null,
    status: {
      kind: "todo",
      label: "To do",
      detail: null,
      workStartedAt: null,
      chatMissing: false,
    },
  };
}

function Harness({
  rows,
  onDelete,
}: {
  rows: readonly TaskRowModel[];
  onDelete: (id: TodoId) => void;
}) {
  const now = new Date(2026, 9, 2, 13);
  const selection = useTaskSelection(rows, {
    createTodo: vi.fn(),
    deleteTodo: onDelete,
  });
  return (
    <TaskCardSurface
      selection={selection}
      now={now}
      mutations={{ updateTodo: vi.fn(), updateTodoAsync: vi.fn() }}
    >
      <div role="list">
        {rows.map((row) => (
          <TaskListItem
            key={row.todo.id}
            row={row}
            selected={selection.selectedTodoId === row.todo.id}
            onSelect={() => selection.select(row.todo.id)}
            now={now}
            onUpdate={vi.fn()}
            onDelete={() => selection.removeTask(row.todo.id)}
          />
        ))}
      </div>
    </TaskCardSurface>
  );
}

it("deletes a task directly from the row button without selecting it", async () => {
  const onDelete = vi.fn();
  const row = makeRow("todo-row-delete", "Clean up logs");
  const screen = await render(<Harness rows={[row]} onDelete={onDelete} />);
  try {
    await page.getByRole("button", { name: "Delete task: Clean up logs" }).click();
    expect(onDelete).toHaveBeenCalledWith(row.todo.id);
    await expect
      .element(page.getByRole("region", { name: "Task details" }))
      .not.toBeInTheDocument();
  } finally {
    await screen.unmount();
  }
});

it("deletes the selected task from inside TaskCard and closes the card", async () => {
  const onDelete = vi.fn();
  const row = makeRow("todo-card-delete", "Ship release");
  const screen = await render(<Harness rows={[row]} onDelete={onDelete} />);
  try {
    await page.getByRole("button", { name: "Ship release", exact: true }).click();
    const card = page.getByRole("region", { name: "Task details" });
    await expect.element(card).toBeVisible();
    await card.getByRole("button", { name: "Delete task", exact: true }).click();
    expect(onDelete).toHaveBeenCalledWith(row.todo.id);
    await expect.element(card).not.toBeInTheDocument();
  } finally {
    await screen.unmount();
  }
});
