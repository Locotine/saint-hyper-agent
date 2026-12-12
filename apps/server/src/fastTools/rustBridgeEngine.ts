// FILE: rustBridgeEngine.ts
// Purpose: Persistent multiplexed loopback TCP client connecting `apps/server` to
//          the native Rust `fast_tools_host` in `apps/desktop-rust` with per-request
//          timeouts and automatic fallback to the TypeScript engine on transport failure.
// Layer: Fast Tools infrastructure

import * as Net from "node:net";

import {
  FAST_TOOLS_MAX_MESSAGE_BYTES,
  FAST_TOOLS_PROTOCOL_VERSION,
  type FastToolsBridgeOp,
  type FastToolsBridgeResponseEnvelope,
  type FastToolsErrorCode,
  type FastToolsPatchLinesRequest,
  type FastToolsPatchLinesResponse,
  type FastToolsPatchStructuredRequest,
  type FastToolsPatchStructuredResponse,
  type FastToolsReadRequest,
  type FastToolsReadResponse,
  type FastToolsReplaceInFilesRequest,
  type FastToolsReplaceInFilesResponse,
  type FastToolsRepoMapRequest,
  type FastToolsRepoMapResponse,
  type FastToolsSearchRequest,
  type FastToolsSearchResponse,
  type FastToolsSyntaxCheckRequest,
  type FastToolsSyntaxResult,
  type FastToolsWriteFileRequest,
  type FastToolsWriteFileResponse,
} from "@saint/contracts";

import type { FastToolsEngine } from "./engine.ts";
import { FastToolsError } from "./paths.ts";

export interface RustFastToolsBridgeConfig {
  readonly port: number;
  readonly token: string;
  readonly host?: string | undefined;
  readonly requestTimeoutMs?: number | undefined;
  readonly connectTimeoutMs?: number | undefined;
}

export class RustBridgeTransportError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "RustBridgeTransportError";
  }
}

interface PendingRequest {
  readonly resolve: (value: unknown) => void;
  readonly reject: (reason: unknown) => void;
  readonly timer: ReturnType<typeof setTimeout>;
}

const DEFAULT_REQUEST_TIMEOUT_MS = 10_000;
const DEFAULT_CONNECT_TIMEOUT_MS = 2_000;

export function readRustFastToolsBridgeEnv(
  env: NodeJS.ProcessEnv = process.env,
): RustFastToolsBridgeConfig | null {
  const rawPort = env.SAINT_RUST_TOOLS_PORT?.trim();
  const token = env.SAINT_RUST_TOOLS_TOKEN?.trim();
  if (!rawPort || !token) return null;
  const port = Number.parseInt(rawPort, 10);
  if (!Number.isInteger(port) || port <= 0 || port > 65_535) return null;
  return { port, token };
}

class RustBridgeConnection {
  private socket: Net.Socket | null = null;
  private connecting: Promise<Net.Socket> | null = null;
  private buffer = "";
  private nextId = 1;
  private readonly pending = new Map<string, PendingRequest>();
  private disposed = false;

  constructor(private readonly config: RustFastToolsBridgeConfig) {}

  private failAllPending(reason: Error): void {
    for (const [id, entry] of this.pending) {
      clearTimeout(entry.timer);
      entry.reject(reason);
      this.pending.delete(id);
    }
  }

  private resetSocket(reason: Error): void {
    const existing = this.socket;
    this.socket = null;
    this.buffer = "";
    if (existing && !existing.destroyed) {
      existing.destroy();
    }
    this.failAllPending(reason);
  }

  private handleLine(line: string): void {
    if (line.length === 0) return;
    let parsed: FastToolsBridgeResponseEnvelope;
    try {
      parsed = JSON.parse(line) as FastToolsBridgeResponseEnvelope;
    } catch {
      this.resetSocket(new RustBridgeTransportError("Received malformed JSON from Rust host."));
      return;
    }
    const id = typeof parsed?.id === "string" ? parsed.id : "";
    const entry = this.pending.get(id);
    if (!entry) return;
    this.pending.delete(id);
    clearTimeout(entry.timer);
    if (this.pending.size === 0) {
      this.socket?.unref();
    }

    if (parsed.ok) {
      entry.resolve(parsed.result);
    } else {
      const code = (parsed.error?.code ?? "internal") as FastToolsErrorCode;
      const message = parsed.error?.message ?? "Rust fast tools host returned an error.";
      if (code === "unauthorized" || code === "internal") {
        entry.reject(new RustBridgeTransportError(`${code}: ${message}`));
      } else {
        entry.reject(new FastToolsError(code, message));
      }
    }
  }

  private async ensureConnected(): Promise<Net.Socket> {
    if (this.disposed) {
      throw new RustBridgeTransportError("Rust fast tools bridge is disposed.");
    }
    if (this.socket && !this.socket.destroyed && this.socket.writable) {
      return this.socket;
    }
    if (this.connecting) {
      return this.connecting;
    }

    const connectTimeoutMs = this.config.connectTimeoutMs ?? DEFAULT_CONNECT_TIMEOUT_MS;
    const host = this.config.host ?? "127.0.0.1";

    const promise = new Promise<Net.Socket>((resolve, reject) => {
      let settled = false;
      let handshakeBuffer = "";

      const socket = Net.createConnection({ host, port: this.config.port });
      socket.setNoDelay(true);
      socket.setEncoding("utf8");

      const timer = setTimeout(() => {
        if (settled) return;
        settled = true;
        socket.destroy();
        reject(
          new RustBridgeTransportError(
            `Timed out connecting to Rust fast tools bridge on ${host}:${this.config.port}.`,
          ),
        );
      }, connectTimeoutMs);

      const failHandshake = (err: Error) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        socket.destroy();
        reject(err);
      };

      const onHandshakeData = (chunk: string) => {
        handshakeBuffer += chunk;
        if (Buffer.byteLength(handshakeBuffer, "utf8") > 65_536) {
          failHandshake(new RustBridgeTransportError("Handshake response exceeded size limit."));
          return;
        }
        const newlineIndex = handshakeBuffer.indexOf("\n");
        if (newlineIndex < 0) return;

        const firstLine = handshakeBuffer.slice(0, newlineIndex).trim();
        const remainder = handshakeBuffer.slice(newlineIndex + 1);

        let ack: { readonly type?: string; readonly version?: number; readonly message?: string };
        try {
          ack = JSON.parse(firstLine) as typeof ack;
        } catch {
          failHandshake(new RustBridgeTransportError("Malformed handshake JSON from Rust host."));
          return;
        }
        if (ack.type !== "ready" || ack.version !== FAST_TOOLS_PROTOCOL_VERSION) {
          failHandshake(
            new RustBridgeTransportError(
              ack.message ?? `Unexpected Rust bridge handshake: ${firstLine}`,
            ),
          );
          return;
        }

        settled = true;
        clearTimeout(timer);
        socket.off("data", onHandshakeData);
        socket.off("error", onHandshakeError);
        socket.off("close", onHandshakeClose);

        this.socket = socket;
        this.buffer = remainder;

        socket.on("data", (data: string) => {
          this.buffer += data;
          if (Buffer.byteLength(this.buffer, "utf8") > FAST_TOOLS_MAX_MESSAGE_BYTES * 2) {
            this.resetSocket(
              new RustBridgeTransportError("Rust bridge response exceeded message size limit."),
            );
            return;
          }
          let nl = this.buffer.indexOf("\n");
          while (nl >= 0) {
            const line = this.buffer.slice(0, nl).trim();
            this.buffer = this.buffer.slice(nl + 1);
            this.handleLine(line);
            nl = this.buffer.indexOf("\n");
          }
        });

        socket.on("error", (err: Error) => {
          this.resetSocket(
            new RustBridgeTransportError(`Rust bridge socket error: ${err.message}`),
          );
        });

        socket.on("close", () => {
          this.resetSocket(new RustBridgeTransportError("Rust bridge socket closed unexpectedly."));
        });

        // Process any lines that arrived in the same TCP packet as the handshake ack.
        let nl = this.buffer.indexOf("\n");
        while (nl >= 0) {
          const line = this.buffer.slice(0, nl).trim();
          this.buffer = this.buffer.slice(nl + 1);
          this.handleLine(line);
          nl = this.buffer.indexOf("\n");
        }
        if (this.pending.size === 0) {
          socket.unref();
        }

        resolve(socket);
      };

      const onHandshakeError = (err: Error) => {
        failHandshake(new RustBridgeTransportError(`Rust bridge connect error: ${err.message}`));
      };

      const onHandshakeClose = () => {
        failHandshake(new RustBridgeTransportError("Rust bridge closed during handshake."));
      };

      socket.on("data", onHandshakeData);
      socket.on("error", onHandshakeError);
      socket.on("close", onHandshakeClose);
      socket.once("connect", () => {
        const hello = JSON.stringify({ type: "hello", token: this.config.token });
        socket.write(`${hello}\n`);
      });
    });

    this.connecting = promise;
    try {
      return await promise;
    } finally {
      if (this.connecting === promise) {
        this.connecting = null;
      }
    }
  }

  async call<Result>(op: FastToolsBridgeOp, params: unknown): Promise<Result> {
    const socket = await this.ensureConnected();
    const id = String(this.nextId++);
    const payload = `${JSON.stringify({ id, op, params })}\n`;
    if (Buffer.byteLength(payload, "utf8") > FAST_TOOLS_MAX_MESSAGE_BYTES) {
      throw new FastToolsError("invalid_input", "Request payload exceeds bridge size limit.");
    }

    const timeoutMs = this.config.requestTimeoutMs ?? DEFAULT_REQUEST_TIMEOUT_MS;
    return new Promise<Result>((resolve, reject) => {
      socket.ref();
      const timer = setTimeout(() => {
        this.pending.delete(id);
        if (this.pending.size === 0) {
          this.socket?.unref();
        }
        reject(
          new RustBridgeTransportError(
            `Rust bridge request "${op}" timed out after ${timeoutMs}ms.`,
          ),
        );
      }, timeoutMs);

      this.pending.set(id, {
        resolve: resolve as (value: unknown) => void,
        reject,
        timer,
      });

      socket.write(payload, (err) => {
        if (err) {
          const entry = this.pending.get(id);
          if (entry) {
            this.pending.delete(id);
            clearTimeout(entry.timer);
            entry.reject(new RustBridgeTransportError(`Rust bridge write failed: ${err.message}`));
          }
        }
      });
    });
  }

  dispose(): void {
    this.disposed = true;
    this.resetSocket(new RustBridgeTransportError("Rust bridge disposed."));
  }
}

export function createRustBridgeFastToolsEngine(
  config: RustFastToolsBridgeConfig,
): FastToolsEngine {
  const connection = new RustBridgeConnection(config);
  return {
    backend: "rust",
    read: (request: FastToolsReadRequest) =>
      connection.call<FastToolsReadResponse>("read", request),
    search: (request: FastToolsSearchRequest) =>
      connection.call<FastToolsSearchResponse>("search", request),
    patchLines: (request: FastToolsPatchLinesRequest) =>
      connection.call<FastToolsPatchLinesResponse>("patchLines", request),
    replaceInFiles: (request: FastToolsReplaceInFilesRequest) =>
      connection.call<FastToolsReplaceInFilesResponse>("replaceInFiles", request),
    patchStructured: (request: FastToolsPatchStructuredRequest) =>
      connection.call<FastToolsPatchStructuredResponse>("patchStructured", request),
    syntaxCheck: (request: FastToolsSyntaxCheckRequest) =>
      connection.call<FastToolsSyntaxResult>("syntaxCheck", request),
    repoMap: (request: FastToolsRepoMapRequest) =>
      connection.call<FastToolsRepoMapResponse>("repoMap", request),
    writeFile: (request: FastToolsWriteFileRequest) =>
      connection.call<FastToolsWriteFileResponse>("writeFile", request),
    dispose: () => connection.dispose(),
  };
}

/**
 * Wraps a Rust bridge engine with transparent per-request fallback to the
 * TypeScript engine on transport failure. Domain errors (`FastToolsError`)
 * are never swallowed. Fallback warnings are emitted at most once per outage.
 */
export function createResilientFastToolsEngine(input: {
  readonly primary: FastToolsEngine;
  readonly fallback: FastToolsEngine;
  readonly onFallback?: (op: FastToolsBridgeOp, error: Error) => void;
}): FastToolsEngine {
  let warnedOutage = false;

  const run = async <T>(
    op: FastToolsBridgeOp,
    primaryCall: () => Promise<T>,
    fallbackCall: () => Promise<T>,
  ): Promise<T> => {
    try {
      const result = await primaryCall();
      warnedOutage = false;
      return result;
    } catch (error) {
      if (error instanceof FastToolsError) {
        throw error;
      }
      if (!warnedOutage) {
        warnedOutage = true;
        const normalized = error instanceof Error ? error : new Error(String(error));
        if (input.onFallback) {
          input.onFallback(op, normalized);
        } else {
          console.warn(
            `[fast-tools] Rust bridge unavailable on "${op}"; falling back to TypeScript engine: ${normalized.message}`,
          );
        }
      }
      return fallbackCall();
    }
  };

  return {
    backend: input.primary.backend,
    read: (req) =>
      run(
        "read",
        () => input.primary.read(req),
        () => input.fallback.read(req),
      ),
    search: (req) =>
      run(
        "search",
        () => input.primary.search(req),
        () => input.fallback.search(req),
      ),
    patchLines: (req) =>
      run(
        "patchLines",
        () => input.primary.patchLines(req),
        () => input.fallback.patchLines(req),
      ),
    replaceInFiles: (req) =>
      run(
        "replaceInFiles",
        () => input.primary.replaceInFiles(req),
        () => input.fallback.replaceInFiles(req),
      ),
    patchStructured: (req) =>
      run(
        "patchStructured",
        () => input.primary.patchStructured(req),
        () => input.fallback.patchStructured(req),
      ),
    syntaxCheck: (req) =>
      run(
        "syntaxCheck",
        () => input.primary.syntaxCheck(req),
        () => input.fallback.syntaxCheck(req),
      ),
    repoMap: (req) =>
      run(
        "repoMap",
        () => input.primary.repoMap(req),
        () => input.fallback.repoMap(req),
      ),
    writeFile: (req) =>
      run(
        "writeFile",
        () => input.primary.writeFile(req),
        () => input.fallback.writeFile(req),
      ),
    dispose: () => {
      input.primary.dispose?.();
      input.fallback.dispose?.();
    },
  };
}
