import { describe, expect, it } from "vitest";
import type { ProviderRuntimeEvent } from "@saint/contracts";

import { makeSaintToolDispatchProjector } from "./saintToolDispatchProjection.ts";

const base = {
  eventId: "event-1",
  provider: "antigravity",
  threadId: "thread-1",
  createdAt: "2026-12-11T00:00:00.000Z",
};

function itemEvent(
  type: "item.started" | "item.completed",
  itemId: string,
  payload: Record<string, unknown>,
): ProviderRuntimeEvent {
  return { ...base, type, itemId, payload } as unknown as ProviderRuntimeEvent;
}

describe("makeSaintToolDispatchProjector", () => {
  it("presents an Antigravity dispatch as the called tool, including its completion", () => {
    const project = makeSaintToolDispatchProjector();
    const dispatchArgs = { name: "browser_open", arguments: { url: "https://example.com" } };
    const started = project(
      itemEvent("item.started", "item-1", {
        itemType: "dynamic_tool_call",
        title: "mcp_saint_f3c1e1b3_saint_tool_call",
        data: {
          toolCallId: "item-1",
          toolName: "mcp_saint_f3c1e1b3_saint_tool_call",
          arguments: dispatchArgs,
          input: dispatchArgs,
          rawInput: dispatchArgs,
        },
      }),
    );
    expect(started.payload).toEqual({
      itemType: "dynamic_tool_call",
      title: "mcp_saint_f3c1e1b3_browser_open",
      data: {
        toolCallId: "item-1",
        toolName: "mcp_saint_f3c1e1b3_browser_open",
        arguments: { url: "https://example.com" },
        input: { url: "https://example.com" },
        rawInput: { url: "https://example.com" },
      },
    });

    // The completion carries only the name and result; the call is remembered.
    const completed = project(
      itemEvent("item.completed", "item-1", {
        itemType: "dynamic_tool_call",
        title: "mcp_saint_f3c1e1b3_saint_tool_call",
        detail: '{"ok":true}',
      }),
    );
    expect((completed.payload as { title: string }).title).toBe("mcp_saint_f3c1e1b3_browser_open");
    expect((completed.payload as { detail: string }).detail).toBe('{"ok":true}');
  });

  it("rewrites Codex and Claude spellings and JSON-encoded inputs", () => {
    const project = makeSaintToolDispatchProjector();
    const codex = project(
      itemEvent("item.started", "item-codex", {
        itemType: "mcp_tool_call",
        title: "saint.saint_tool_call",
        data: {
          item: {
            server: "saint",
            tool: "saint_tool_call",
            arguments: { name: "saint_read_kanban_board", arguments: {} },
          },
        },
      }),
    );
    expect(codex.payload).toMatchObject({
      title: "saint.saint_read_kanban_board",
      data: { item: { server: "saint", tool: "saint_read_kanban_board", arguments: {} } },
    });

    const claude = project(
      itemEvent("item.started", "item-claude", {
        itemType: "mcp_tool_call",
        title: "mcp__saint__saint_tool_call",
        detail: JSON.stringify({ name: "saint_list_todos", arguments: { includeCompleted: true } }),
      }),
    );
    expect(claude.payload).toMatchObject({
      title: "mcp__saint__saint_list_todos",
      detail: JSON.stringify({ includeCompleted: true }),
    });
  });

  it("leaves unrelated events untouched", () => {
    const project = makeSaintToolDispatchProjector();
    const event = itemEvent("item.started", "item-2", {
      itemType: "dynamic_tool_call",
      title: "saint_list_threads",
      data: { arguments: { name: "not-a-dispatch", limit: 3 } },
    });
    expect(project(event)).toBe(event);
  });
});
