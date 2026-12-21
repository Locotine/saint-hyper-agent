// Values that depend only on the run: process IDs, commit hashes over commits whose
// time is the run's, file and event clocks, and measured work durations. Each is replaced
// by a placeholder of its kind, so a missing value or a wrong type still shows.
function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

const COMMIT_SHA = /^[0-9a-f]{40}$/;

function comparableField(key: string, value: unknown): unknown {
  if ((key === "pid" || key === "ppid") && typeof value === "number") return "<pid>";
  if (key === "commitSha" && typeof value === "string" && COMMIT_SHA.test(value))
    return "<commit-sha>";
  if ((key === "mtimeMs" || key === "timestampMs") && typeof value === "number")
    return "<epoch-ms>";
  // Zero work stays visible; any measured amount is equivalent.
  if (key === "agentWorkMs" && typeof value === "number" && value > 0) return "<work-ms>";
  return comparableRuntimeValues(value);
}

export function comparableRuntimeValues(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(comparableRuntimeValues);
  if (!isRecord(value)) return value;
  return Object.fromEntries(
    Object.entries(value).map(([key, item]) => [key, comparableField(key, item)]),
  );
}
