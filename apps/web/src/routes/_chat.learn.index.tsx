// FILE: _chat.learn.index.tsx
// Purpose: Registers the Learn page under the shared chat shell.
// Layer: Route
// Exports: Route

import { createFileRoute } from "@tanstack/react-router";

import { LearnView } from "~/components/learn/LearnView";

export const Route = createFileRoute("/_chat/learn/")({
  component: LearnView,
});
