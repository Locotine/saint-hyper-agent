import type { AutomationDefinition, ModelSelection } from "@saint/contracts";
import { describe, expect, it } from "vitest";

import type { Project, SidebarThreadSummary } from "~/types";
import {
  buildContinuePrompt,
  buildLessonPrompt,
  learningChats,
  learningProjectOf,
  lessonTitle,
  scheduledLessonPreset,
  splitLearningAutomations,
} from "./learn.logic";

const folder = "/home/me/learning";
const modelSelection: ModelSelection = { provider: "codex", model: "gpt-5.5" };

describe("lesson prompts", () => {
  it("holds only the method and what the learner wrote", () => {
    expect(buildLessonPrompt("studyPlan", "  Linear algebra\n")).toBe("Study plan: Linear algebra");
    expect(buildLessonPrompt("explainText", "One.\nTwo.")).toBe("Explain a text:\n\nOne.\nTwo.");
    expect(buildLessonPrompt("auto", " Graphs ")).toBe("Graphs");
  });

  it("goes on with a topic by its title", () => {
    const topic = { name: "pqc.md", title: "PQC", step: null, updatedAt: "2026-12-25T00:00:00Z" };
    expect(buildContinuePrompt(topic)).toBe("Continue: PQC");
  });

  it("titles a chat with the first line, shortened", () => {
    expect(lessonTitle("  Graphs \nand a long text")).toBe("Graphs");
    expect(lessonTitle("a".repeat(200))).toHaveLength(80);
  });

  it("drafts a weekday lesson, with or without a topic", () => {
    const withTopic = scheduledLessonPreset({ modelSelection, projectId: "p1", topic: "Graphs" });
    expect(withTopic).toMatchObject({
      projectId: "p1",
      modelSelection,
      name: "Graphs",
      scheduleKind: "weekdays",
      timeOfDay: "09:00",
    });
    expect(withTopic.prompt).toContain("Scheduled lesson: Graphs");
    expect(scheduledLessonPreset({ modelSelection, projectId: "p1", topic: " " }).name).toBe(
      "Daily lesson",
    );
  });
});

describe("what belongs to Learn", () => {
  it("finds the project by its folder, whatever the trailing slash", () => {
    const projects = [
      { id: "other", kind: "project", cwd: "/home/me" },
      { id: "learning", kind: "project", cwd: "/home/me/learning/" },
    ] as unknown as Project[];
    expect(learningProjectOf(projects, folder)?.id).toBe("learning");
    expect(learningProjectOf(projects, undefined)).toBeNull();
  });

  it("lists the project's open chats, last used first", () => {
    const thread = (id: string, updatedAt: string, extra: object = {}) =>
      ({ id, projectId: "learning", createdAt: updatedAt, updatedAt, ...extra }) as never;
    const threads: SidebarThreadSummary[] = [
      thread("old", "2026-12-01"),
      thread("new", "2026-12-20"),
      thread("archived", "2026-12-21", { archivedAt: "2026-12-22" }),
      thread("subagent", "2026-12-21", { parentThreadId: "new" }),
      thread("elsewhere", "2026-12-21", { projectId: "other" }),
    ];
    expect(learningChats(threads, "learning").map((entry) => entry.id)).toEqual(["new", "old"]);
    expect(learningChats(threads, null)).toEqual([]);
  });

  it("shows the project's automations and the ones the user added", () => {
    const definitions = [
      { id: "a", projectId: "learning" },
      { id: "b", projectId: "other" },
      { id: "c", projectId: "other" },
    ] as unknown as AutomationDefinition[];
    const { lessons, others } = splitLearningAutomations(definitions, "learning", ["c", "gone"]);
    expect(lessons.map((entry) => entry.id)).toEqual(["a", "c"]);
    expect(others.map((entry) => entry.id)).toEqual(["b"]);
  });
});
