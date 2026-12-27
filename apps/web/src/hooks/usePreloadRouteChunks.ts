import { useEffect } from "react";
import { useRouter } from "@tanstack/react-router";

/** Warms the thread route chunk as soon as the root commits.
 *
 *  Thread routes are reached through programmatic `navigate()` calls (keyboard
 *  shortcut, the "New thread" button), so the router's intent-based preloading
 *  never fires for them. For a brand-new thread the chunk download/parse cost
 *  lands right on the draft-landing paint, so warming it is the largest single
 *  lever for new-chat startup time. Settings loads when it is first opened: its
 *  bundle is large and most sessions never use it.
 */
export function usePreloadRouteChunks() {
  const router = useRouter();

  useEffect(() => {
    // New-task navigation is a primary startup action. Warm that route as soon
    // as the root commits so an immediate click never waits for the browser's
    // idle callback (which can be delayed for several seconds during hydration).
    router.preloadRoute({ to: "/$threadId", params: { threadId: "chunk-preload" } }).catch(() => {
      // Preloading is best-effort; navigation falls back to loading on demand.
    });
  }, [router]);
}
