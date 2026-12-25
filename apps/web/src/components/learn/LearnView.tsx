// FILE: LearnView.tsx
// Purpose: The Learn page: start a lesson with the tutor, go on with a topic, open a past lesson
//          chat, and schedule lessons. Everything runs in the learning folder on this computer.
// Layer: Web learn view
// Exports: LearnView

import type { AutomationDefinition, LearningStatus, ModelSelection } from "@saint/contracts";
import { getDefaultModel } from "@saint/shared/model";
import { useMutation, useQuery } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { type ReactNode, useMemo, useState } from "react";

import { useAppSettings } from "~/appSettings";
import { FilterPillGroup } from "~/components/FilterPillGroup";
import { RouteInsetSurface } from "~/components/RouteInsetSurface";
import { RouteSurface, RouteSurfaceHeader } from "~/components/RouteSurface";
import { FlowStepModelPicker } from "~/components/flows/FlowStepModelPicker";
import { ComposerPickerMenuPopup } from "~/components/chat/ComposerPickerMenuPopup";
import { Button } from "~/components/ui/button";
import { Menu, MenuCheckboxItem, MenuTrigger } from "~/components/ui/menu";
import { Textarea } from "~/components/ui/textarea";
import { toastManager } from "~/components/ui/toast";
import { resolveDefaultModelSelection } from "~/composerDraftModels";
import { useDefaultModelSelection } from "~/hooks/useDefaultModelSelection";
import type { AutomationFormState } from "~/lib/automationForm";
import { CentralIcon } from "~/lib/central-icons";
import { formatRelativeTime } from "~/lib/relativeTime";
import {
  AutomationCreateDialog,
  AutomationListRow,
  automationRowSubtitle,
  useAutomationListClock,
} from "~/routes/-automations.list";
import { automationListRowIcon, useAutomations } from "~/routes/-automations.shared";
import { useStore } from "~/store";
import { createSidebarThreadSummariesSelector } from "~/storeSelectors";
import { ELEVATED_HOVER_SURFACE_CLASS_NAME } from "~/surfaceStyles";
import { cn } from "~/lib/utils";
import { buildModelSelection } from "~/providerModelOptions";
import {
  buildContinuePrompt,
  buildLessonPrompt,
  LEARN_METHOD_OPTIONS,
  learningChats,
  learningProjectOf,
  type LearnMethod,
  lessonTitle,
  scheduledLessonPreset,
  splitLearningAutomations,
} from "./learn.logic";
import { learningStatusQueryOptions, openLearningProject, useStartLesson } from "./learnQueries";

/** Lesson chats shown before "Show all". */
const CHAT_PREVIEW_COUNT = 5;

const selectAllThreads = createSidebarThreadSummariesSelector();

function LearnSection({
  title,
  actions,
  children,
}: {
  readonly title: string;
  readonly actions?: ReactNode;
  readonly children: ReactNode;
}) {
  return (
    <section aria-label={title} className="flex flex-col gap-1">
      <div className="flex min-h-7 items-center justify-between gap-2 px-2">
        <h2 className="text-ui font-medium text-muted-foreground">{title}</h2>
        {actions}
      </div>
      {children}
    </section>
  );
}

function LearnRow({
  title,
  detail,
  meta,
  disabled,
  onClick,
}: {
  readonly title: string;
  readonly detail?: string | null;
  readonly meta: string;
  readonly disabled?: boolean;
  readonly onClick: () => void;
}) {
  return (
    <button
      type="button"
      disabled={disabled}
      onClick={onClick}
      className={cn(
        "flex w-full items-center gap-3 rounded-md px-2 py-2 text-left disabled:opacity-64",
        ELEVATED_HOVER_SURFACE_CLASS_NAME,
      )}
    >
      <span className="flex min-w-0 flex-1 flex-col gap-0.5">
        <span className="truncate text-ui-lg text-foreground">{title}</span>
        {detail ? <span className="truncate text-ui text-muted-foreground">{detail}</span> : null}
      </span>
      <span className="shrink-0 text-ui tabular-nums text-muted-foreground">{meta}</span>
    </button>
  );
}

export function LearnView() {
  const statusQuery = useQuery(learningStatusQueryOptions());
  const status = statusQuery.data;
  const startLesson = useStartLesson();
  const [topic, setTopic] = useState("");
  const [method, setMethod] = useState<LearnMethod>("auto");
  const methodOption =
    LEARN_METHOD_OPTIONS.find((option) => option.value === method) ?? LEARN_METHOD_OPTIONS[0];
  const { settings, updateSettings } = useAppSettings();
  const settingsSelection = useDefaultModelSelection();
  const defaultSelection = useMemo(
    () =>
      settingsSelection ??
      buildModelSelection(settings.defaultProvider, getDefaultModel(settings.defaultProvider)),
    [settings.defaultProvider, settingsSelection],
  );
  const modelSelection = settings.learnModelSelection ?? defaultSelection;
  // Another model starts on the effort chosen in Settings, as the default one does.
  const pickModel = (next: ModelSelection | null) =>
    updateSettings({
      learnModelSelection:
        next && !next.options
          ? ({
              ...resolveDefaultModelSelection({
                defaultProvider: next.provider,
                defaultModel: next.model,
                defaultEffort: settings.defaultEffort,
              }),
              ...next,
            } as ModelSelection)
          : next,
    });
  const canStart = topic.trim().length > 0 && !startLesson.isPending;

  const start = () => {
    if (!canStart) return;
    startLesson.mutate({
      title: lessonTitle(topic),
      prompt: buildLessonPrompt(method, topic),
      modelSelection,
    });
  };

  return (
    <RouteInsetSurface>
      <RouteSurface>
        <RouteSurfaceHeader />
        <div className="min-h-0 flex-1 overflow-y-auto">
          <div className="mx-auto flex w-full max-w-[52rem] flex-col gap-8 px-6 pt-10 pb-20">
            <header className="flex flex-col gap-1">
              <h1 className="text-2xl font-semibold tracking-tight text-foreground">Learn</h1>
              <p className="text-ui text-muted-foreground">
                A private tutor that remembers where you are. Lessons run on this computer.
              </p>
            </header>

            <form
              className="flex flex-col gap-3"
              onSubmit={(event) => {
                event.preventDefault();
                start();
              }}
            >
              <Textarea
                className="border-[color:var(--color-border)]"
                aria-label="What do you want to learn?"
                placeholder={methodOption.placeholder}
                value={topic}
                onChange={(event) => setTopic(event.target.value)}
                onKeyDown={(event) => {
                  if (event.key !== "Enter" || event.nativeEvent.isComposing) return;
                  if (!event.metaKey && !event.ctrlKey) return;
                  event.preventDefault();
                  start();
                }}
              />
              <div className="flex flex-col gap-1">
                <FilterPillGroup
                  ariaLabel="Teaching method"
                  className="flex-wrap"
                  value={method}
                  options={LEARN_METHOD_OPTIONS}
                  onChange={setMethod}
                />
                <p className="px-2 text-ui-sm text-muted-foreground">{methodOption.hint}</p>
              </div>
              <div className="flex items-center justify-between gap-2">
                <FlowStepModelPicker
                  compact
                  className="min-w-0"
                  selection={settings.learnModelSelection}
                  defaultSelection={defaultSelection}
                  projectCwd={status?.folder ?? ""}
                  disabled={startLesson.isPending}
                  onChange={pickModel}
                />
                <Button type="submit" size="sm" className="shrink-0" disabled={!canStart}>
                  {startLesson.isPending ? "Starting..." : "Start"}
                </Button>
              </div>
            </form>

            {statusQuery.isError ? (
              <p role="alert" className="px-2 text-ui text-destructive">
                Couldn't read the learning folder: {statusQuery.error.message}
              </p>
            ) : null}

            {status && status.topics.length > 0 ? (
              <LearnSection title="Continue">
                {status.topics.map((entry) => (
                  <LearnRow
                    key={entry.name}
                    title={entry.title}
                    detail={entry.step}
                    meta={formatRelativeTime(entry.updatedAt)}
                    disabled={startLesson.isPending}
                    onClick={() =>
                      startLesson.mutate({
                        title: lessonTitle(entry.title),
                        prompt: buildContinuePrompt(entry),
                        modelSelection,
                      })
                    }
                  />
                ))}
              </LearnSection>
            ) : null}

            <LessonChats status={status} />
            <ScheduledLessons status={status} topic={topic} modelSelection={modelSelection} />

            {status ? (
              <p className="px-2 text-ui-sm break-words text-muted-foreground">
                The tutor's guide and your progress are kept in {status.folder}
              </p>
            ) : null}
          </div>
        </div>
      </RouteSurface>
    </RouteInsetSurface>
  );
}

function useLearningProjectId(status: LearningStatus | undefined) {
  return useStore((state) => learningProjectOf(state.projects, status?.folder)?.id ?? null);
}

function LessonChats({ status }: { readonly status: LearningStatus | undefined }) {
  const navigate = useNavigate();
  const projectId = useLearningProjectId(status);
  const threads = useStore(selectAllThreads);
  const chats = useMemo(() => learningChats(threads, projectId), [projectId, threads]);
  const [showsAll, setShowsAll] = useState(false);
  if (chats.length === 0) return null;
  const shown = showsAll ? chats : chats.slice(0, CHAT_PREVIEW_COUNT);
  return (
    <LearnSection
      title="Lessons"
      actions={
        chats.length > CHAT_PREVIEW_COUNT ? (
          <Button size="xs" variant="ghost" onClick={() => setShowsAll(!showsAll)}>
            {showsAll ? "Show less" : `Show all ${chats.length}`}
          </Button>
        ) : null
      }
    >
      {shown.map((thread) => (
        <LearnRow
          key={thread.id}
          title={thread.title}
          meta={formatRelativeTime(thread.updatedAt ?? thread.createdAt)}
          onClick={() => void navigate({ to: "/$threadId", params: { threadId: thread.id } })}
        />
      ))}
    </LearnSection>
  );
}

function ScheduledLessons({
  status,
  topic,
  modelSelection,
}: {
  readonly status: LearningStatus | undefined;
  readonly topic: string;
  readonly modelSelection: ModelSelection;
}) {
  const navigate = useNavigate();
  const projectId = useLearningProjectId(status);
  const { settings, updateSettings } = useAppSettings();
  const { data, createMutation, runsByAutomationId } = useAutomations();
  const now = useAutomationListClock();
  const threads = useStore(selectAllThreads);
  const threadIds = useMemo(() => new Set<string>(threads.map((thread) => thread.id)), [threads]);
  const [dialogOpen, setDialogOpen] = useState(false);
  const [preset, setPreset] = useState<Partial<AutomationFormState>>();
  const addedIds = settings.learnAutomationIds;
  const { lessons, others } = splitLearningAutomations(data.definitions, projectId, addedIds);
  // Lessons of the learning folder always show; the menu picks among the rest.
  const pickable = [
    ...lessons.filter((definition) => definition.projectId !== projectId),
    ...others,
  ];

  const openSchedule = useMutation({
    mutationFn: openLearningProject,
    onSuccess: (learningProjectId) => {
      setPreset(scheduledLessonPreset({ projectId: learningProjectId, topic, modelSelection }));
      setDialogOpen(true);
    },
    onError: (error) =>
      toastManager.add({
        type: "error",
        title: "Couldn't open the learning folder",
        description: error.message,
      }),
  });

  const openLesson = (definition: AutomationDefinition) => {
    // The lesson itself is what the learner wants; its settings are one click away from there.
    const threadId = runsByAutomationId
      .get(definition.id)
      ?.find((run) => run.threadId && threadIds.has(run.threadId))?.threadId;
    if (threadId) {
      void navigate({ to: "/$threadId", params: { threadId } });
    } else {
      void navigate({
        to: "/automations/$automationId",
        params: { automationId: definition.id },
      });
    }
  };

  return (
    <LearnSection
      title="Scheduled lessons"
      actions={
        <div className="flex items-center gap-1">
          {pickable.length > 0 ? (
            <Menu>
              <MenuTrigger render={<Button size="xs" variant="ghost" />}>Add existing</MenuTrigger>
              <ComposerPickerMenuPopup align="end" className="max-w-80">
                {pickable.map((definition) => (
                  <MenuCheckboxItem
                    key={definition.id}
                    checked={addedIds.includes(definition.id)}
                    onCheckedChange={(checked) =>
                      updateSettings({
                        learnAutomationIds: checked
                          ? [...addedIds, definition.id]
                          : addedIds.filter((id) => id !== definition.id),
                      })
                    }
                  >
                    <span className="truncate">{definition.name}</span>
                  </MenuCheckboxItem>
                ))}
              </ComposerPickerMenuPopup>
            </Menu>
          ) : null}
          <Button
            size="xs"
            variant="ghost"
            disabled={openSchedule.isPending}
            onClick={() => openSchedule.mutate()}
          >
            Schedule
          </Button>
        </div>
      }
    >
      {lessons.length === 0 ? (
        <p className="px-2 text-ui text-muted-foreground">
          No scheduled lessons yet. Schedule one, or add an automation you already study with.
        </p>
      ) : (
        lessons.map((definition) => {
          const latestRun = runsByAutomationId.get(definition.id)?.[0] ?? null;
          const icon = automationListRowIcon(definition, latestRun);
          return (
            <AutomationListRow
              key={definition.id}
              dimmed={!definition.enabled}
              onClick={() => openLesson(definition)}
              leading={<CentralIcon name={icon.name} className={icon.className} />}
              title={definition.name}
              detail={automationRowSubtitle(definition, latestRun, now)}
            />
          );
        })
      )}
      <AutomationCreateDialog
        open={dialogOpen}
        onOpenChange={setDialogOpen}
        createAutomation={(input, onCreated) =>
          createMutation.mutate(input, { onSuccess: onCreated })
        }
        busy={createMutation.isPending}
        preset={preset}
      />
    </LearnSection>
  );
}
