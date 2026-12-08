import { Cause } from "effect";
import { describe, expect, it } from "vitest";

import { formatAcpConnectionClosedDetail } from "../../provider/acp/AcpSessionRuntime.ts";
import { describeOrchestrationUnexpectedCause } from "./OrchestrationEngine.ts";

describe("describeOrchestrationUnexpectedCause", () => {
  it("surfaces actionable disk-full guidance for nested SQLiteError causes", () => {
    const sqliteErr = new Error("SQLiteError: database or disk is full");
    const wrapped = new Error("Failed to execute statement", { cause: sqliteErr });
    const message = describeOrchestrationUnexpectedCause(Cause.die(wrapped));
    expect(message).toContain("Disk is full");
    expect(message).toContain("Free up disk space");
  });

  it("detects ENOSPC and SQLITE_BUSY causes", () => {
    expect(
      describeOrchestrationUnexpectedCause(Cause.die(new Error("ENOSPC: no space left on device"))),
    ).toContain("Disk is full");
    expect(
      describeOrchestrationUnexpectedCause(Cause.die(new Error("SQLITE_BUSY: database is locked"))),
    ).toContain("temporarily busy");
  });

  it("returns undefined for unrelated defects so the default message is preserved", () => {
    expect(describeOrchestrationUnexpectedCause(Cause.die(new Error("boom")))).toBeUndefined();
  });
});

describe("formatAcpConnectionClosedDetail", () => {
  it("enriches ACP connection closed errors with child exit code and ANSI-stripped stderr", () => {
    expect(
      formatAcpConnectionClosedDetail({
        baseMessage: "ACP connection closed",
        exitCode: 1,
        stderrTail: ["\u001b[31mError: ENOSPC: no space left on device\u001b[0m"],
      }),
    ).toBe(
      "ACP connection closed (process exited with code 1: Error: ENOSPC: no space left on device)",
    );
  });

  it("leaves unrelated transport errors untouched", () => {
    expect(
      formatAcpConnectionClosedDetail({
        baseMessage: "Request timed out",
        exitCode: 1,
        stderrTail: ["some stderr"],
      }),
    ).toBe("Request timed out");
  });
});
