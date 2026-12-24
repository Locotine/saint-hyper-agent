// FILE: SidebarSortableProjects.tsx
// Purpose: A manually sorted project list: drag a project's header to move it. Shared by this
//          computer's projects and each connected host's.
// Layer: Sidebar UI
// Exports: SidebarSortableProjects, SortableProjectHandleProps

import type { ProjectId } from "@saint/contracts";
import {
  closestCorners,
  DndContext,
  type CollisionDetection,
  type DragEndEvent,
  PointerSensor,
  pointerWithin,
  useSensor,
  useSensors,
} from "@dnd-kit/core";
import { restrictToFirstScrollableAncestor, restrictToVerticalAxis } from "@dnd-kit/modifiers";
import { SortableContext, useSortable, verticalListSortingStrategy } from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";
import type { ReactNode } from "react";

import { SidebarMenu } from "./ui/sidebar";

export type SortableProjectHandleProps = Pick<
  ReturnType<typeof useSortable>,
  "attributes" | "listeners" | "setActivatorNodeRef"
>;

const POINTER_SENSOR_OPTIONS = { activationConstraint: { distance: 6 } };

const projectCollisionDetection: CollisionDetection = (args) => {
  const pointerCollisions = pointerWithin(args);
  return pointerCollisions.length > 0 ? pointerCollisions : closestCorners(args);
};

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
    <li
      ref={setNodeRef}
      style={{
        transform: CSS.Translate.toString(transform),
        transition,
      }}
      className={`group/menu-item relative rounded-md ${
        isDragging ? "z-20 opacity-80" : ""
      } ${isOver && !isDragging ? "ring-1 ring-primary/40" : ""}`}
      data-sidebar="menu-item"
      data-slot="sidebar-menu-item"
    >
      {children({ attributes, listeners, setActivatorNodeRef })}
    </li>
  );
}

export function SidebarSortableProjects(props: {
  projectIds: readonly ProjectId[];
  className: string;
  onDragStart: () => void;
  onDragEnd: (event: DragEndEvent) => void;
  onDragCancel: () => void;
  renderProject: (projectId: ProjectId, handleProps: SortableProjectHandleProps) => ReactNode;
}) {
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
      <SidebarMenu className={props.className}>
        <SortableContext items={[...props.projectIds]} strategy={verticalListSortingStrategy}>
          {props.projectIds.map((projectId) => (
            <SortableProjectItem key={projectId} projectId={projectId}>
              {(handleProps) => props.renderProject(projectId, handleProps)}
            </SortableProjectItem>
          ))}
        </SortableContext>
      </SidebarMenu>
    </DndContext>
  );
}
