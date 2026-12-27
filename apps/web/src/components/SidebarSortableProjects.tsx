// FILE: SidebarSortableProjects.tsx
// Purpose: A manually sorted project list: drag a project's header to move it. Shared by this
//          computer's projects and each connected host's.
// Layer: Sidebar UI
// Exports: SidebarSortableProjects, SidebarProjectSlot, SidebarProjectSlots,
//          SortableProjectHandleProps

import type { ProjectId } from "@saint/contracts";
import {
  closestCorners,
  DndContext,
  type CollisionDetection,
  type DragEndEvent,
  type DragStartEvent,
  PointerSensor,
  pointerWithin,
  useSensor,
  useSensors,
} from "@dnd-kit/core";
import { restrictToFirstScrollableAncestor, restrictToVerticalAxis } from "@dnd-kit/modifiers";
import { SortableContext, useSortable, verticalListSortingStrategy } from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";
import { memo, type ReactNode } from "react";

import type { WindowedList } from "~/hooks/useWindowedList";
import { SidebarMenu, SidebarMenuItem } from "./ui/sidebar";

export type SortableProjectHandleProps = Pick<
  ReturnType<typeof useSortable>,
  "attributes" | "listeners" | "setActivatorNodeRef"
>;

const POINTER_SENSOR_OPTIONS = { activationConstraint: { distance: 6 } };

const projectCollisionDetection: CollisionDetection = (args) => {
  const pointerCollisions = pointerWithin(args);
  return pointerCollisions.length > 0 ? pointerCollisions : closestCorners(args);
};

/** Windowing of a long project list: which projects have their rows, and the box of the others. */
export interface SidebarProjectSlots {
  /** Projects whose rows are mounted, in list order. */
  readonly mountedIds: readonly ProjectId[];
  readonly slotRef: WindowedList["slotRef"];
  readonly handlers: WindowedList["handlers"];
  /** CSS height of a project whose rows are not mounted; undefined while they are. */
  readonly placeholderHeight: (projectId: ProjectId) => string | undefined;
}

/** One project's place in the list; it stays when a scroll takes the project's rows away. */
export const SidebarProjectSlot = memo(function SidebarProjectSlot({
  projectId,
  slotRef,
  placeholderHeight,
  children,
}: {
  projectId: ProjectId;
  slotRef: WindowedList["slotRef"];
  placeholderHeight: string | undefined;
  children: ReactNode;
}) {
  return (
    <SidebarMenuItem
      ref={slotRef}
      data-window-key={projectId}
      className="rounded-md"
      aria-hidden={placeholderHeight === undefined ? undefined : true}
      style={placeholderHeight === undefined ? undefined : { height: placeholderHeight }}
    >
      {children}
    </SidebarMenuItem>
  );
});

function SortableProjectItem({
  projectId,
  children,
}: {
  projectId: ProjectId;
  children: (handleProps: SortableProjectHandleProps) => ReactNode;
}) {
  const {
    attributes,
    listeners,
    setActivatorNodeRef,
    setNodeRef,
    transform,
    transition,
    isDragging,
    isOver,
  } = useSortable({ id: projectId });
  return (
    <div
      ref={setNodeRef}
      style={{
        transform: CSS.Translate.toString(transform),
        transition,
      }}
      className={`relative rounded-md ${
        isDragging ? "z-20 opacity-80" : ""
      } ${isOver && !isDragging ? "ring-1 ring-primary/40" : ""}`}
    >
      {children({ attributes, listeners, setActivatorNodeRef })}
    </div>
  );
}

export function SidebarSortableProjects(props: {
  projectIds: readonly ProjectId[];
  className: string;
  /** Set when the list is long enough to mount only the projects near the viewport. */
  slots?: SidebarProjectSlots;
  onDragStart: (event: DragStartEvent) => void;
  onDragEnd: (event: DragEndEvent) => void;
  onDragCancel: () => void;
  renderProject: (projectId: ProjectId, handleProps: SortableProjectHandleProps) => ReactNode;
}) {
  const { slots } = props;
  const sensors = useSensors(useSensor(PointerSensor, POINTER_SENSOR_OPTIONS));
  return (
    <DndContext
      sensors={sensors}
      collisionDetection={projectCollisionDetection}
      modifiers={[restrictToVerticalAxis, restrictToFirstScrollableAncestor]}
      onDragStart={props.onDragStart}
      onDragEnd={props.onDragEnd}
      onDragCancel={props.onDragCancel}
    >
      <SidebarMenu className={props.className} {...slots?.handlers}>
        <SortableContext
          items={[...(slots?.mountedIds ?? props.projectIds)]}
          strategy={verticalListSortingStrategy}
        >
          {props.projectIds.map((projectId) => {
            const placeholderHeight = slots?.placeholderHeight(projectId);
            return (
              <SidebarProjectSlot
                key={projectId}
                projectId={projectId}
                slotRef={slots?.slotRef}
                placeholderHeight={placeholderHeight}
              >
                {placeholderHeight === undefined ? (
                  <SortableProjectItem projectId={projectId}>
                    {(handleProps) => props.renderProject(projectId, handleProps)}
                  </SortableProjectItem>
                ) : null}
              </SidebarProjectSlot>
            );
          })}
        </SortableContext>
      </SidebarMenu>
    </DndContext>
  );
}
