// FILE: scannerAutonomy.ts
// Purpose: Self-contained scanner host-glob matcher and autonomy-level helpers used by
//          Cyber Security's online/dynamic scanner gates.
// Layer: Server cyber security scanners (pure)

export type ScannerAutonomyLevel = "L0" | "L1" | "L2" | "L3" | "L4";

const AUTONOMY_ORDER: ReadonlyArray<ScannerAutonomyLevel> = ["L0", "L1", "L2", "L3", "L4"];

export const autonomyAtLeast = (
  level: ScannerAutonomyLevel,
  floor: ScannerAutonomyLevel,
): boolean => AUTONOMY_ORDER.indexOf(level) >= AUTONOMY_ORDER.indexOf(floor);

export function globMatch(pattern: string, value: string): boolean {
  const source = pattern
    .split("*")
    .map((part) => part.replace(/[.+?^${}()|[\]\\]/g, "\\$&"))
    .join(".*");
  return new RegExp(`^${source}$`, "i").test(value);
}

/** Provider/registry hosts that scanners must never accidentally allowlist as target hosts. */
export const PROVIDER_EGRESS_HOSTS: ReadonlyArray<string> = [
  "*.anthropic.com",
  "anthropic.com",
  "*.claude.ai",
  "claude.ai",
  "*.openai.com",
  "openai.com",
  "chatgpt.com",
  "*.chatgpt.com",
  "*.googleapis.com",
  "github.com",
  "*.github.com",
  "*.githubusercontent.com",
  "registry.npmjs.org",
  "pypi.org",
  "files.pythonhosted.org",
];
