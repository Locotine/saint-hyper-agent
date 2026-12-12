import { spawn } from "node:child_process";
import * as Net from "node:net";
import { access, mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { describe, expect, it, vi } from "vitest";

import {
  computeFileEtag,
  computeLineHash,
  createResilientFastToolsEngine,
  createRustBridgeFastToolsEngine,
  createTsFastToolsEngine,
  FastToolsError,
  xxh32,
} from "./index.ts";
import { runGoldenSuite } from "./fixtures/goldenCases.ts";

describe("FastTools hashline & xxHash32", () => {
  it("matches official xxHash32 test vectors and trims trailing horizontal whitespace", () => {
    const enc = new TextEncoder();
    expect(xxh32(enc.encode(""), 0)).toBe(0x02cc5d05);
    expect(xxh32(enc.encode("a"), 0)).toBe(0x550d7456);
    expect(xxh32(enc.encode("abcd"), 0)).toBe(0xa3643705);
    expect(xxh32(enc.encode("0123456789abcdef0123456789abcdef"), 0)).toBe(0xeb888d30);

    expect(computeLineHash("const x = 1;")).toBe(computeLineHash("const x = 1;   \t\r"));
    expect(computeLineHash("const x = 1;")).toMatch(/^[0-9a-z]{2}$/);
    expect(computeFileEtag(enc.encode("hello\n"))).toMatch(/^[0-9a-f]{16}$/);
  });
});

describe("TsFastToolsEngine golden suite", () => {
  it("passes every golden read, outline, search, patch, replace, structured, syntax, and security case", async () => {
    const engine = createTsFastToolsEngine();
    const snapshot = await runGoldenSuite(engine);
    expect(snapshot.patchUpdatedFile).toContain("return helper(a + b + 1);");
  });
});

describe("RustBridgeFastToolsEngine protocol & fallback resilience", () => {
  it("authenticates, multiplexes concurrent requests over one socket, and propagates FastToolsError", async () => {
    const token = "test-bridge-secret-token";
    const tsEngine = createTsFastToolsEngine();
    let acceptedConnections = 0;

    const server = Net.createServer((socket) => {
      acceptedConnections += 1;
      socket.setEncoding("utf8");
      let authed = false;
      let buf = "";
      socket.on("data", (chunk: string) => {
        buf += chunk;
        let nl = buf.indexOf("\n");
        while (nl >= 0) {
          const line = buf.slice(0, nl).trim();
          buf = buf.slice(nl + 1);
          if (!authed) {
            const hello = JSON.parse(line) as { type: string; token: string };
            if (hello.type === "hello" && hello.token === token) {
              authed = true;
              socket.write(`${JSON.stringify({ type: "ready", version: 1 })}\n`);
            } else {
              socket.write(
                `${JSON.stringify({ type: "error", code: "unauthorized", message: "bad token" })}\n`,
              );
              socket.end();
            }
          } else {
            const req = JSON.parse(line) as {
              id: string;
              op: string;
              params: Record<string, unknown>;
            };
            void (async () => {
              try {
                let result: unknown;
                if (req.op === "read") result = await tsEngine.read(req.params as never);
                else if (req.op === "search") result = await tsEngine.search(req.params as never);
                else if (req.op === "patchLines")
                  result = await tsEngine.patchLines(req.params as never);
                else if (req.op === "replaceInFiles")
                  result = await tsEngine.replaceInFiles(req.params as never);
                else if (req.op === "patchStructured")
                  result = await tsEngine.patchStructured(req.params as never);
                else if (req.op === "syntaxCheck")
                  result = await tsEngine.syntaxCheck(req.params as never);
                else if (req.op === "repoMap") result = await tsEngine.repoMap(req.params as never);
                else if (req.op === "writeFile")
                  result = await tsEngine.writeFile(req.params as never);
                socket.write(`${JSON.stringify({ id: req.id, ok: true, result })}\n`);
              } catch (error) {
                const code = error instanceof FastToolsError ? error.code : "internal";
                const message = error instanceof Error ? error.message : String(error);
                socket.write(
                  `${JSON.stringify({ id: req.id, ok: false, error: { code, message } })}\n`,
                );
              }
            })();
          }
          nl = buf.indexOf("\n");
        }
      });
    });

    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
    const address = server.address() as Net.AddressInfo;
    const bridge = createRustBridgeFastToolsEngine({ port: address.port, token });

    try {
      const workspace = await mkdtemp(path.join(os.tmpdir(), "saint-bridge-mux-"));
      try {
        await writeFile(path.join(workspace, "a.ts"), "export const a = 1;\n");
        await writeFile(path.join(workspace, "b.ts"), "export const b = 2;\n");

        // Concurrent requests share ONE persistent socket
        const [r1, r2, s1] = await Promise.all([
          bridge.read({ cwd: workspace, path: "a.ts", mode: "lines" }),
          bridge.read({ cwd: workspace, path: "b.ts", mode: "lines" }),
          bridge.search({ cwd: workspace, query: "export const" }),
        ]);
        expect(r1.unchanged).toBe(false);
        expect(r2.unchanged).toBe(false);
        expect(s1.totalMatches).toBe(2);
        expect(acceptedConnections).toBe(1);

        // Domain errors propagate as FastToolsError without dropping the socket
        await expect(
          bridge.read({ cwd: workspace, path: "../escape.ts", mode: "lines" }),
        ).rejects.toMatchObject({ code: "escapes_workspace" });

        // Golden suite runs cleanly end-to-end through the TCP bridge
        await runGoldenSuite(bridge);
      } finally {
        await rm(workspace, { recursive: true, force: true, maxRetries: 10, retryDelay: 50 });
      }
    } finally {
      bridge.dispose?.();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });

  it("falls back transparently to TS when bridge dies mid-flight and warns once per outage", async () => {
    const workspace = await mkdtemp(path.join(os.tmpdir(), "saint-bridge-fallback-"));
    await writeFile(path.join(workspace, "demo.ts"), "export const answer = 42;\n");

    const deadBridge = createRustBridgeFastToolsEngine({
      port: 1,
      token: "unused",
      connectTimeoutMs: 250,
    });
    const onFallback = vi.fn();
    const resilient = createResilientFastToolsEngine({
      primary: deadBridge,
      fallback: createTsFastToolsEngine(),
      onFallback,
    });

    try {
      const first = await resilient.read({ cwd: workspace, path: "demo.ts", mode: "lines" });
      const second = await resilient.search({ cwd: workspace, query: "answer" });
      expect(first.unchanged).toBe(false);
      expect(second.totalMatches).toBe(1);
      // Warning emitted once for the outage, not spammed on every call
      expect(onFallback).toHaveBeenCalledTimes(1);
    } finally {
      resilient.dispose?.();
      await rm(workspace, { recursive: true, force: true, maxRetries: 10, retryDelay: 50 });
    }
  });

  it("does NOT swallow domain errors by retrying on fallback", async () => {
    const onFallback = vi.fn();
    const fallbackRead = vi.fn();
    const primary = createTsFastToolsEngine();
    const resilient = createResilientFastToolsEngine({
      primary,
      fallback: {
        ...createTsFastToolsEngine(),
        read: fallbackRead,
      },
      onFallback,
    });

    await expect(
      resilient.read({ cwd: os.tmpdir(), path: "../nope.ts", mode: "lines" }),
    ).rejects.toMatchObject({ code: "escapes_workspace" });
    expect(onFallback).not.toHaveBeenCalled();
    expect(fallbackRead).not.toHaveBeenCalled();
  });

  it("matches TsFastToolsEngine bit-for-bit against live Rust fast_tools_host when built", async () => {
    const repoRoot = path.resolve(import.meta.dirname, "../../../..");
    const ext = process.platform === "win32" ? ".exe" : "";
    const candidates = [
      path.join(repoRoot, `apps/desktop-rust/target/release/examples/fast_tools_bridge${ext}`),
      path.join(repoRoot, `apps/desktop-rust/target/debug/examples/fast_tools_bridge${ext}`),
    ];
    let binaryPath: string | null = null;
    for (const candidate of candidates) {
      try {
        await access(candidate);
        binaryPath = candidate;
        break;
      } catch {
        // try next
      }
    }
    if (!binaryPath) {
      // Skipped cleanly when the optional Rust example binary has not been built.
      return;
    }

    const child = spawn(binaryPath, [], { stdio: ["pipe", "pipe", "pipe"] });
    const handshake = await new Promise<{ port: number; token: string }>((resolve, reject) => {
      let stdout = "";
      let stderr = "";
      const timer = setTimeout(() => {
        child.kill();
        reject(new Error(`Timed out starting Rust bridge example: ${stderr}`));
      }, 10_000);
      child.stdout.setEncoding("utf8");
      child.stderr.setEncoding("utf8");
      child.stderr.on("data", (chunk: string) => {
        stderr += chunk;
      });
      child.stdout.on("data", (chunk: string) => {
        stdout += chunk;
        const nl = stdout.indexOf("\n");
        if (nl >= 0) {
          clearTimeout(timer);
          resolve(JSON.parse(stdout.slice(0, nl).trim()) as { port: number; token: string });
        }
      });
    });

    const rustEngine = createRustBridgeFastToolsEngine({
      port: handshake.port,
      token: handshake.token,
    });
    const tsEngine = createTsFastToolsEngine();

    try {
      const [tsSnap, rustSnap] = await Promise.all([
        runGoldenSuite(tsEngine),
        runGoldenSuite(rustEngine),
      ]);

      expect(rustSnap.readLines).toEqual(tsSnap.readLines);
      expect(rustSnap.readUnchanged).toEqual(tsSnap.readUnchanged);
      expect(rustSnap.outlineTs).toEqual(tsSnap.outlineTs);
      expect(rustSnap.outlineRs).toEqual(tsSnap.outlineRs);
      expect(rustSnap.outlinePy).toEqual(tsSnap.outlinePy);
      expect(rustSnap.readSymbol).toEqual(tsSnap.readSymbol);
      expect(rustSnap.searchLiteral).toEqual(tsSnap.searchLiteral);
      expect(rustSnap.searchRegexContext).toEqual(tsSnap.searchRegexContext);
      expect(rustSnap.patchUpdatedFile).toBe(tsSnap.patchUpdatedFile);
      expect(rustSnap.patchApplied).toEqual(tsSnap.patchApplied);
      expect(rustSnap.patchStale).toEqual(tsSnap.patchStale);
      expect(rustSnap.replaceDryRun).toEqual(tsSnap.replaceDryRun);
      expect(rustSnap.replaceMaxFilesRejected).toEqual(tsSnap.replaceMaxFilesRejected);
      expect(rustSnap.replaceExpectedMismatch).toEqual(tsSnap.replaceExpectedMismatch);
      expect(rustSnap.replaceApplied).toEqual(tsSnap.replaceApplied);
      expect(rustSnap.replaceFilesAfter).toEqual(tsSnap.replaceFilesAfter);
      expect(rustSnap.structuredJsonc).toEqual(tsSnap.structuredJsonc);
      expect(rustSnap.structuredJsoncAfter).toBe(tsSnap.structuredJsoncAfter);
      expect(rustSnap.structuredToml).toEqual(tsSnap.structuredToml);
      expect(rustSnap.structuredTomlAfter).toBe(tsSnap.structuredTomlAfter);
      expect((rustSnap.syntaxErrorResult as { ok: boolean }).ok).toBe(false);
      expect(rustSnap.repoMapResult).toEqual(tsSnap.repoMapResult);
      expect(rustSnap.searchLongLine).toEqual(tsSnap.searchLongLine);
      expect(rustSnap.writeFileCreated).toEqual(tsSnap.writeFileCreated);
      expect(rustSnap.writeFileConflict).toEqual(tsSnap.writeFileConflict);
      expect(rustSnap.writeFileUpdated).toEqual(tsSnap.writeFileUpdated);
      expect(rustSnap.writeFileAfter).toBe(tsSnap.writeFileAfter);
    } finally {
      rustEngine.dispose?.();
      child.stdin.end();
      child.kill();
    }
  });
});
