import { expect, it } from "vitest";

import { runIdleCacheReclaimers } from "./rendererIdleCacheRegistry";
import {
  cacheSyntaxHighlightedHtml,
  getCachedSyntaxHighlightedHtml,
  getSyntaxHighlighterPromise,
} from "./syntaxHighlighting";

it("releases highlighted HTML when idle and keeps the highlighter mounted blocks read", async () => {
  const highlighter = getSyntaxHighlighterPromise("text");
  cacheSyntaxHighlightedHtml("key", "<pre></pre>", "code");
  expect(getCachedSyntaxHighlightedHtml("key")).toBe("<pre></pre>");

  runIdleCacheReclaimers({ force: true });

  expect(getCachedSyntaxHighlightedHtml("key")).toBeNull();
  expect(getSyntaxHighlighterPromise("text")).toBe(highlighter);
  await highlighter;
});
