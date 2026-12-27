// FILE: SidebarProjectList.tsx
// Purpose: This computer's projects in the sidebar, in their sorted or hand-made order. A long list
//          mounts, and polls Git for, only the projects near the viewport; the others keep an empty
//          box of the same height, so scrolling, dragging and the scrollbar behave as if all were
//          there.
// Layer: Sidebar UI
// Exports: SidebarProjectList, projectPlaceholderHeight

import { autoAnimate } from "@formkit/auto-animate";
import type { DragEndEvent } from "@dnd-kit/core";
import type { ProjectId, ThreadId } from "@saint/contracts";
import { scopeLocalThread } from "@saint/shared/hostId";
import { useLayoutEffect, useRef, useState, type ReactNode } from "react";

import { useStableValue } from "~/hooks/useStableValue";
import { useThreadPullRequests, type ThreadPullRequest } from "~/hooks/useThreadPullRequests";
import { useWindowedList } from "~/hooks/useWindowedList";
import { useNestedThreadsStore } from "~/nestedThreadsStore";
import { arraysShallowEqual } from "~/storeNormalization";
import type { Project, SidebarThreadSummary } from "~/types";
import type { SidebarDerivedProjectData } from "./Sidebar.logic";
import {
  SidebarProjectSlot,
  SidebarSortableProjects,
  type SidebarProjectSlots,
  type SortableProjectHandleProps,
} from "./SidebarSortableProjects";
import { SidebarMenu } from "./ui/sidebar";

const LIST_ANIMATION_OPTIONS = { duration: 180, easing: "ease-out" } as const;

/** Row height of `SIDEBAR_ROW_HEIGHT_CLASS_NAME`; the rest are the list's fixed rem sizes. */
const ROW_HEIGHT = "var(--app-density-row-height,1.75rem)";
const GAP_REM = 0.125; // gap-0.5, and the pt-0.5 between a project's header and its threads
const PAGING_ROW_REM = 1.75; // SidebarThreadPagingRow (h-7)
const NESTED_SUMMARY_REM = 1.5; // the folded line of SidebarNestedThreads (h-6)

/** The height a project's rows would take, without mounting them. */
export function projectPlaceholderHeight(input: {
  expanded: boolean;
  data: SidebarDerivedProjectData | undefined;
  nestedThreadsByParentId: ReadonlyMap<string, readonly { readonly id: ThreadId }[]>;
  openNestedThreadIds: readonly string[];
}): string {
  const { expanded, data, nestedThreadsByParentId, openNestedThreadIds } = input;
  let rows = 1;
  let rem = GAP_REM;
  // The rows of one list and the gaps between them; a parent's nested sessions are a row below it.
  const addList = (threadIds: readonly ThreadId[]) => {
    rows += threadIds.length;
    rem += Math.max(0, threadIds.length - 1) * GAP_REM;
    for (const threadId of threadIds) {
      const nested = nestedThreadsByParentId.get(threadId);
      if (!nested) continue;
      rem += GAP_REM;
      if (openNestedThreadIds.includes(scopeLocalThread(threadId))) {
        addList(nested.map((thread) => thread.id));
      } else {
        rem += NESTED_SUMMARY_REM;
      }
    }
  };
  if (expanded && data) {
    addList(data.visibleEntries.map((entry) => entry.rowId));
    if (data.canShowMoreThreads || data.canShowLessThreads) {
      rem += PAGING_ROW_REM + (data.visibleEntries.length > 0 ? GAP_REM : 0);
    }
  }
  return `calc(${rows} * ${ROW_HEIGHT} + ${rem}rem)`;
}

export function SidebarProjectList(props: {
  projects: readonly Project[];
  projectDataById: ReadonlyMap<ProjectId, SidebarDerivedProjectData>;
  projectCwdById: ReadonlyMap<ProjectId, string>;
  nestedThreadsByParentId: ReadonlyMap<string, readonly SidebarThreadSummary[]>;
  /** Projects are dragged into order by hand. */
  manual: boolean;
  onDragStart: () => void;
  onDragEnd: (event: DragEndEvent) => void;
  onDragCancel: () => void;
  renderProject: (
    project: Project,
    dragHandleProps: SortableProjectHandleProps | null,
    prByThreadId: ReadonlyMap<ThreadId, ThreadPullRequest>,
  ) => ReactNode;
}) {
  const { projects, projectDataById, nestedThreadsByParentId, manual, renderProject } = props;
  const openNestedThreadIds = useNestedThreadsStore((store) => store.openThreadIds);
  const [draggingId, setDraggingId] = useState<ProjectId | null>(null);
  const windows = useWindowedList(projects.map((project) => project.id));
  const mountedProjects = projects.filter(
    (project) => !windows.mounted || windows.mounted.has(project.id) || project.id === draggingId,
  );
  const mountedIds = useStableValue(
    mountedProjects.map((project) => project.id),
    arraysShallowEqual,
  );
  // PR badges poll Git per checkout, so only the projects whose rows are mounted ask for them.
  const mountedThreads = useStableValue(
    mountedProjects.flatMap((project) =>
      (projectDataById.get(project.id)?.visibleEntries ?? []).map((entry) => entry.thread),
    ),
    arraysShallowEqual,
  );
  const prByThreadId = useThreadPullRequests({
    threads: mountedThreads,
    projectCwdById: props.projectCwdById,
  });

  const projectById = new Map(projects.map((project) => [project.id, project]));
  const mountedIdSet = new Set(mountedIds);
  const slots: SidebarProjectSlots = {
    mountedIds,
    slotRef: windows.slotRef,
    handlers: windows.handlers,
    placeholderHeight: (projectId) =>
      mountedIdSet.has(projectId)
        ? undefined
        : projectPlaceholderHeight({
            expanded: projectById.get(projectId)?.expanded ?? false,
            data: projectDataById.get(projectId),
            nestedThreadsByParentId,
            openNestedThreadIds,
          }),
  };

  const menuRef = useRef<HTMLUListElement>(null);
  useLayoutEffect(() => {
    if (!menuRef.current) return;
    const animation = autoAnimate(menuRef.current, LIST_ANIMATION_OPTIONS);
    return () => animation.destroy?.();
  }, [manual]);

  if (manual) {
    return (
      <SidebarSortableProjects
        projectIds={projects.map((project) => project.id)}
        className="gap-3"
        slots={slots}
        onDragStart={(event) => {
          setDraggingId(event.active.id as ProjectId);
          props.onDragStart();
        }}
        onDragEnd={(event) => {
          setDraggingId(null);
          props.onDragEnd(event);
        }}
        onDragCancel={() => {
          setDraggingId(null);
          props.onDragCancel();
        }}
        renderProject={(projectId, dragHandleProps) => {
          const project = projectById.get(projectId);
          return project ? renderProject(project, dragHandleProps, prByThreadId) : null;
        }}
      />
    );
  }
  return (
    <SidebarMenu ref={menuRef} className="gap-3" {...slots.handlers}>
      {projects.map((project) => {
        const placeholderHeight = slots.placeholderHeight(project.id);
        return (
          <SidebarProjectSlot
            key={project.id}
            projectId={project.id}
            slotRef={slots.slotRef}
            placeholderHeight={placeholderHeight}
          >
            {placeholderHeight === undefined ? renderProject(project, null, prByThreadId) : null}
          </SidebarProjectSlot>
        );
      })}
    </SidebarMenu>
  );
}
