// Two projects created in the same millisecond are ordered by their random IDs on both
// servers, so such ties are put in a stable order before outputs are compared. Projects
// with different creation times keep their order, and a wrong order still shows.
function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function tieKey(project: unknown): [string, string, string] | null {
  if (!isRecord(project) || typeof project.createdAt !== "string") return null;
  return [
    project.createdAt,
    typeof project.kind === "string" ? project.kind : "",
    typeof project.title === "string" ? project.title : "",
  ];
}

function orderedProjects(projects: unknown[]): unknown[] {
  const keys = projects.map(tieKey);
  if (keys.some((key) => key === null)) return projects;
  const indexed = projects.map((project, index) => ({ project, index, key: keys[index]! }));
  const sorted = [...indexed].toSorted((a, b) => {
    if (a.key[0] !== b.key[0]) return a.index - b.index;
    return (
      a.key[1].localeCompare(b.key[1]) || a.key[2].localeCompare(b.key[2]) || a.index - b.index
    );
  });
  // Only runs of equal creation times are reordered; the server's order between runs stays.
  const result: unknown[] = [];
  for (let start = 0; start < indexed.length; ) {
    let end = start + 1;
    while (end < indexed.length && indexed[end]!.key[0] === indexed[start]!.key[0]) end += 1;
    const run = indexed.slice(start, end);
    const ids = new Set(run.map((entry) => entry.index));
    result.push(...sorted.filter((entry) => ids.has(entry.index)).map((entry) => entry.project));
    start = end;
  }
  return result;
}

export function comparableProjectOrder(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(comparableProjectOrder);
  if (!isRecord(value)) return value;
  return Object.fromEntries(
    Object.entries(value).map(([key, item]) => [
      key,
      key === "projects" && Array.isArray(item)
        ? orderedProjects(item).map(comparableProjectOrder)
        : comparableProjectOrder(item),
    ]),
  );
}
