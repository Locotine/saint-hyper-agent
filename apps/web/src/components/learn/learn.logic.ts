// FILE: learn.logic.ts
// Purpose: The Learn page's rules: teaching methods, the tutor's first message, which chats and
//          automations belong to it, and the draft of a scheduled lesson.
// Layer: Web learn logic
// Exports: LEARN_METHOD_OPTIONS, buildLessonPrompt,
//          buildContinuePrompt, lessonTitle, learningProjectOf, learningChats,
//          splitLearningAutomations, scheduledLessonPreset

import type { AutomationDefinition, LearningTopic, ModelSelection } from "@saint/contracts";
import { workspaceRootsEqual } from "@saint/shared/threadWorkspace";

import type { AutomationFormState } from "~/lib/automationForm";
import type { Project, SidebarThreadSummary } from "~/types";

/** The guide's methods; a lesson names one the way the guide lists it (`tutor.md`). */
export const LEARN_METHOD_OPTIONS = [
  {
    value: "auto",
    label: "Auto",
    hint: "The tutor picks how to teach.",
    placeholder: "What do you want to learn? Or paste a text to understand.",
  },
  {
    value: "quickStart",
    label: "Quick start",
    hint: "Start a new topic with what matters most.",
    placeholder: "A skill you want to use soon, and what for.",
  },
  {
    value: "practice",
    label: "Practice",
    hint: "Work through realistic situations.",
    placeholder: "Something you keep getting wrong.",
  },
  {
    value: "explainText",
    label: "Explain a text",
    hint: "Paste a hard text to understand it.",
    placeholder: "Paste the text you do not understand.",
  },
  {
    value: "studyPlan",
    label: "Study plan",
    hint: "Turn a goal and a date into daily tasks.",
    placeholder: "Your goal, how many days you have, and minutes per day.",
  },
  {
    value: "findGaps",
    label: "Find gaps",
    hint: "Answer questions that show what is missing.",
    placeholder: "Something you think you already know well.",
  },
  {
    value: "teachBack",
    label: "Teach back",
    hint: "Explain it yourself and find weak spots.",
    placeholder: "Something you just learned, and your explanation of it.",
  },
] as const;

export type LearnMethod = (typeof LEARN_METHOD_OPTIONS)[number]["value"];

const TITLE_MAX_LENGTH = 80;

/**
 * The first message of a lesson: only what the learner chose and wrote. The server gives the tutor
 * its guide and the learning folder with every chat of that folder.
 */
export function buildLessonPrompt(method: LearnMethod, topic: string): string {
  const text = topic.trim();
  if (method === "auto") return text;
  const label = LEARN_METHOD_OPTIONS.find((option) => option.value === method)?.label;
  return `${label}:${text.includes("\n") ? "\n\n" : " "}${text}`;
}

/** The first message of a lesson that goes on from a progress file. */
export function buildContinuePrompt(topic: LearningTopic): string {
  return `Continue: ${topic.title}`;
}

/** A chat title from what the learner typed: its first line, shortened. */
export function lessonTitle(topic: string): string {
  const line = topic.trim().split("\n", 1)[0]?.trim() ?? "";
  return line.length > TITLE_MAX_LENGTH
    ? `${line.slice(0, TITLE_MAX_LENGTH - 1).trimEnd()}…`
    : line;
}

/** The project whose folder is the learning folder, once a first lesson has made it. */
export function learningProjectOf(
  projects: readonly Project[],
  folder: string | undefined,
): Project | null {
  if (!folder) return null;
  return (
    projects.find(
      (project) => project.kind === "project" && workspaceRootsEqual(project.cwd, folder),
    ) ?? null
  );
}

/** The learning project's chats, last used first. */
export function learningChats(
  threads: readonly SidebarThreadSummary[],
  projectId: string | null,
): SidebarThreadSummary[] {
  if (projectId === null) return [];
  return threads
    .filter(
      (thread) =>
        thread.projectId === projectId &&
        !thread.archivedAt &&
        !thread.parentThreadId &&
        !thread.sidechatSourceThreadId,
    )
    .toSorted((a, b) => (b.updatedAt ?? b.createdAt).localeCompare(a.updatedAt ?? a.createdAt));
}

/** Automations shown as scheduled lessons, and the ones that can still be added to them. */
export function splitLearningAutomations(
  definitions: readonly AutomationDefinition[],
  projectId: string | null,
  addedIds: readonly string[],
): { readonly lessons: AutomationDefinition[]; readonly others: AutomationDefinition[] } {
  const added = new Set(addedIds);
  const lessons: AutomationDefinition[] = [];
  const others: AutomationDefinition[] = [];
  for (const definition of definitions) {
    const isLesson = added.has(definition.id) || definition.projectId === projectId;
    (isLesson ? lessons : others).push(definition);
  }
  return { lessons, others };
}

/** The create dialog's draft for a lesson every weekday morning. */
export function scheduledLessonPreset(input: {
  readonly projectId: string;
  readonly topic: string;
  readonly modelSelection: ModelSelection;
}): Partial<AutomationFormState> {
  const topic = input.topic.trim();
  return {
    projectId: input.projectId,
    modelSelection: input.modelSelection,
    name: topic ? lessonTitle(topic) : "Daily lesson",
    prompt: [
      topic ? `Scheduled lesson: ${topic}` : "Scheduled lesson on the topic I studied last.",
      "Go on from the current step. Teach one short lesson with one exercise, then wait for my answer.",
    ].join("\n\n"),
    scheduleKind: "weekdays",
    timeOfDay: "09:00",
    // Progress files live in the folder itself; a worktree would leave them behind.
    worktreeMode: "local",
  };
}
