import { describe, expect, it } from "vitest";

import {
  normalizeWorkspaceWatchDirectories,
  normalizeWorkspaceWatchRelativeDirectory,
  projectWorkspaceChangeStreamKey,
} from "./workspaceWatchKey";

describe("workspaceWatchKey", () => {
  it("normalizes relative directory separators, slashes, whitespace, and dot entries", () => {
    expect(normalizeWorkspaceWatchRelativeDirectory("  src\\nested/  ")).toBe("src/nested");
    expect(normalizeWorkspaceWatchRelativeDirectory("/apps/web///")).toBe("apps/web");
    expect(normalizeWorkspaceWatchRelativeDirectory(".")).toBe("");
    expect(normalizeWorkspaceWatchRelativeDirectory(" / ")).toBe("");

    expect(
      normalizeWorkspaceWatchDirectories(["src/", "apps\\web", ".", "", "src", "apps/web/"]),
    ).toEqual(["apps/web", "src"]);
  });

  it("maps omitted watchGit to the same stream key as watchGit: true, distinct from watchGit: false", () => {
    const omittedKey = projectWorkspaceChangeStreamKey({ cwd: "/remote/repo" });
    const trueKey = projectWorkspaceChangeStreamKey({ cwd: "/remote/repo", watchGit: true });
    const falseKey = projectWorkspaceChangeStreamKey({ cwd: "/remote/repo", watchGit: false });

    expect(omittedKey).toBe(trueKey);
    expect(falseKey).not.toBe(trueKey);
  });

  it("produces identical keys for equivalent directory sets and trimmed roots", () => {
    const first = projectWorkspaceChangeStreamKey({
      cwd: " /remote/repo ",
      directories: ["src\\", ".", "apps/web/", "src"],
      watchGit: false,
    });
    const second = projectWorkspaceChangeStreamKey({
      cwd: "/remote/repo",
      directories: ["apps/web", "src"],
      watchGit: false,
    });

    expect(first).toBe(second);
  });

  it("keeps Windows roots containing colons unambiguous via length prefixing", () => {
    const a = projectWorkspaceChangeStreamKey({ cwd: "C:\\repo:1", watchGit: false });
    const b = projectWorkspaceChangeStreamKey({ cwd: "C:\\repo", watchGit: false });
    expect(a).not.toBe(b);
  });
});
