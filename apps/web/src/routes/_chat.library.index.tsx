// FILE: _chat.library.index.tsx
// Purpose: Registers the Library page under the shared chat shell.
// Layer: Route
// Exports: Route

import { createFileRoute } from "@tanstack/react-router";

import { LibraryView } from "~/components/library/LibraryView";

export const Route = createFileRoute("/_chat/library/")({
  component: LibraryView,
});
