// FILE: quickjsSandbox.ts
// Purpose: Isolated QuickJS-NG singlefile WASM execution engine for Saint Code
//          Mode (`saint_api_execute`). Provides zero-network, zero-filesystem
//          execution with 32 MiB heap cap, deterministic CPU slice interrupts,
//          TypeScript stripping, and host-driven concurrent `Promise.all` RPCs.
// Layer: Agent gateway Code Mode

import { Effect } from "effect";
import type {
  QuickJSContext,
  QuickJSDeferredPromise,
  QuickJSHandle,
  QuickJSWASMModule,
} from "quickjs-emscripten-core";
import ts from "typescript";

export const CODE_MODE_MAX_CODE_BYTES = 64 * 1024;
export const CODE_MODE_MEMORY_LIMIT_BYTES = 32 * 1024 * 1024;
export const CODE_MODE_MAX_STACK_BYTES = 512 * 1024;
export const CODE_MODE_DEFAULT_TIMEOUT_MS = 30_000;
export const CODE_MODE_MAX_TIMEOUT_MS = 120_000;
export const CODE_MODE_CPU_SLICE_MS = 2_000;
export const CODE_MODE_DEFAULT_MAX_RPC_CALLS = 50;
export const CODE_MODE_DEFAULT_RPC_CONCURRENCY = 8;
export const CODE_MODE_MAX_LOG_BYTES = 4 * 1024;

export interface CodeModeRpcRequest {
  readonly root: "saint" | "connectors";
  readonly namespace: string;
  readonly method: string;
  readonly args: Record<string, unknown>;
}

export type CodeModeSandboxOutcome =
  | {
      readonly ok: true;
      readonly value: unknown;
      readonly logs: ReadonlyArray<string>;
      readonly rpcCalls: number;
      readonly durationMs: number;
    }
  | {
      readonly ok: false;
      readonly code:
        | "code_invalid"
        | "code_too_large"
        | "rpc_budget_exceeded"
        | "execution_timeout"
        | "cpu_limit_exceeded"
        | "deadlocked_promise"
        | "runtime_error";
      readonly message: string;
      readonly logs: ReadonlyArray<string>;
      readonly rpcCalls: number;
      readonly durationMs: number;
    };

export interface ExecuteCodeModeSandboxInput {
  readonly code: string;
  readonly invokeRpc: (request: CodeModeRpcRequest) => Effect.Effect<unknown, Error>;
  readonly timeoutMs?: number | undefined;
  readonly cpuSliceMs?: number | undefined;
  readonly memoryLimitBytes?: number | undefined;
  readonly maxRpcCalls?: number | undefined;
  readonly maxConcurrency?: number | undefined;
}

let quickJsModulePromise: Promise<QuickJSWASMModule> | null = null;

export function loadQuickJsSinglefileModule(): Promise<QuickJSWASMModule> {
  quickJsModulePromise ??= (async () => {
    const [{ newQuickJSWASMModuleFromVariant }, variantModule] = await Promise.all([
      import("quickjs-emscripten-core"),
      import("@jitl/quickjs-singlefile-cjs-release-sync"),
    ]);
    const variant = (variantModule as { readonly default?: unknown }).default ?? variantModule;
    return newQuickJSWASMModuleFromVariant(
      variant as Parameters<typeof newQuickJSWASMModuleFromVariant>[0],
    );
  })();
  return quickJsModulePromise;
}

function peelParentheses(node: ts.Expression): ts.Expression {
  let current = node;
  while (ts.isParenthesizedExpression(current)) {
    current = current.expression;
  }
  return current;
}

/**
 * Normalize agent-authored TypeScript/JavaScript into an executable ES2022
 * script defining `globalThis.__saintUserMain(api, console)`.
 */
export function transpileCodeModeSource(rawCode: string): string {
  const trimmed = rawCode.trim();
  if (trimmed.length === 0) {
    throw new Error("Code snippet must not be empty.");
  }

  const ast = ts.createSourceFile(
    "codeModeSnippet.ts",
    trimmed,
    ts.ScriptTarget.ES2022,
    true,
    ts.ScriptKind.TS,
  );

  let wrappedTs: string;
  if (ast.statements.length === 1 && ts.isExpressionStatement(ast.statements[0]!)) {
    const stmt = ast.statements[0]!;
    const inner = peelParentheses(stmt.expression);
    const exprSource = trimmed.slice(stmt.expression.getStart(ast), stmt.expression.getEnd());
    if (ts.isArrowFunction(inner) || ts.isFunctionExpression(inner)) {
      wrappedTs = `const __saintFn = (\n${exprSource}\n);\nglobalThis.__saintUserMain = async (api: any, console: any) => await __saintFn(api, console);\n`;
    } else {
      wrappedTs = `globalThis.__saintUserMain = async (api: any, console: any) => {\n  return (\n${exprSource}\n  );\n};\n`;
    }
  } else {
    wrappedTs = `globalThis.__saintUserMain = async (api: any, console: any) => {\n${trimmed}\n};\n`;
  }

  const transpiled = ts.transpileModule(wrappedTs, {
    compilerOptions: {
      target: ts.ScriptTarget.ES2022,
      module: ts.ModuleKind.None,
      strict: false,
      removeComments: true,
    },
    reportDiagnostics: true,
  });

  const syntaxErrors = (transpiled.diagnostics ?? []).filter(
    (diag) => diag.category === ts.DiagnosticCategory.Error,
  );
  if (syntaxErrors.length > 0) {
    const messages = syntaxErrors.slice(0, 3).map((diag) => {
      const text = ts.flattenDiagnosticMessageText(diag.messageText, " ");
      return text;
    });
    throw new Error(`TypeScript syntax error: ${messages.join("; ")}`);
  }

  return transpiled.outputText;
}

const GUEST_BOOTSTRAP_SCRIPT = `
(() => {
  const rawRpc = globalThis.__saintHostRpc;
  const rawLog = globalThis.__saintHostLog;
  const maxBufferBytes = globalThis.__saintMaxBufferBytes || 33554432;
  delete globalThis.__saintHostRpc;
  delete globalThis.__saintHostLog;
  delete globalThis.__saintMaxBufferBytes;
  delete globalThis.SharedArrayBuffer;

  let allocatedBufferBytes = 0;
  const chargeBufferBytes = (bytes) => {
    const n = Number(bytes) || 0;
    if (n < 0 || allocatedBufferBytes + n > maxBufferBytes) {
      throw new RangeError("out of memory: buffer allocation exceeds sandbox memory limit");
    }
    allocatedBufferBytes += n;
  };
  const OrigArrayBuffer = globalThis.ArrayBuffer;
  if (typeof OrigArrayBuffer === "function") {
    const SafeArrayBuffer = new Proxy(OrigArrayBuffer, {
      construct(target, argArray, newTarget) {
        chargeBufferBytes(argArray[0] ?? 0);
        return Reflect.construct(target, argArray, newTarget);
      },
    });
    globalThis.ArrayBuffer = SafeArrayBuffer;
  }
  for (const name of [
    "Int8Array",
    "Uint8Array",
    "Uint8ClampedArray",
    "Int16Array",
    "Uint16Array",
    "Int32Array",
    "Uint32Array",
    "Float32Array",
    "Float64Array",
    "BigInt64Array",
    "BigUint64Array",
  ]) {
    const Ctor = globalThis[name];
    if (typeof Ctor === "function") {
      const bpe = Ctor.BYTES_PER_ELEMENT || 1;
      globalThis[name] = new Proxy(Ctor, {
        construct(target, argArray, newTarget) {
          const first = argArray[0];
          if (typeof first === "number") {
            chargeBufferBytes(first * bpe);
          } else if (Array.isArray(first)) {
            chargeBufferBytes(first.length * bpe);
          }
          return Reflect.construct(target, argArray, newTarget);
        },
      });
    }
  }

  const jsonParse = JSON.parse;
  const jsonStringify = JSON.stringify;
  globalThis.__saintJsonParse = (str) => jsonParse(str);

  const normalizeArgs = (args) => {
    if (args === undefined || args === null) return "{}";
    if (typeof args !== "object" || Array.isArray(args)) {
      throw new TypeError("API arguments must be an object (or omitted).");
    }
    return jsonStringify(args);
  };

  const makeNamespaceProxy = (root, ns) =>
    new Proxy(Object.create(null), {
      get(_target, prop) {
        if (typeof prop !== "string" || prop === "then") return undefined;
        return (args) => rawRpc(root, ns, prop, normalizeArgs(args));
      },
    });

  const saintRoot = new Proxy(Object.create(null), {
    get(_target, prop) {
      if (typeof prop !== "string" || prop === "then") return undefined;
      if (prop === "call") {
        return (toolName, args) => {
          if (typeof toolName !== "string" || !toolName) {
            throw new TypeError("api.saint.call(toolName, args) requires a string toolName.");
          }
          return rawRpc("saint", "__call__", toolName, normalizeArgs(args));
        };
      }
      if (prop.startsWith("saint_") || prop.startsWith("browser_") || prop.startsWith("device_") || prop.startsWith("computer_")) {
        return (args) => rawRpc("saint", "__call__", prop, normalizeArgs(args));
      }
      return makeNamespaceProxy("saint", prop);
    },
  });

  const connectorsRoot = new Proxy(Object.create(null), {
    get(_target, prop) {
      if (typeof prop !== "string" || prop === "then") return undefined;
      if (prop === "call") {
        return (serverName, toolName, args) => {
          if (typeof serverName !== "string" || typeof toolName !== "string") {
            throw new TypeError("api.connectors.call(serverName, toolName, args) requires string serverName and toolName.");
          }
          return rawRpc("connectors", serverName, toolName, normalizeArgs(args));
        };
      }
      return makeNamespaceProxy("connectors", prop);
    },
  });

  const api = Object.freeze({
    saint: saintRoot,
    connectors: connectorsRoot,
  });

  const formatPart = (item) => {
    if (typeof item === "string") return item;
    try {
      return jsonStringify(item) ?? String(item);
    } catch {
      return String(item);
    }
  };

  const makeLogger = (level) => (...parts) => {
    rawLog(level, parts.map(formatPart).join(" "));
  };

  const safeConsole = Object.freeze({
    log: makeLogger("log"),
    info: makeLogger("info"),
    warn: makeLogger("warn"),
    error: makeLogger("error"),
    debug: makeLogger("debug"),
  });

  globalThis.console = safeConsole;
  globalThis.__saintApi = api;
})();
`;

interface PendingGuestRpc {
  readonly root: "saint" | "connectors";
  readonly namespace: string;
  readonly method: string;
  readonly argsJson: string;
  readonly deferred: QuickJSDeferredPromise;
}

function formatQuickJsError(vm: QuickJSContext, handle: QuickJSHandle): string {
  const dumped: unknown = vm.dump(handle);
  if (typeof dumped === "string") return dumped;
  if (dumped !== null && typeof dumped === "object") {
    const record = dumped as Record<string, unknown>;
    const name = typeof record.name === "string" ? record.name : "Error";
    const message = typeof record.message === "string" ? record.message : JSON.stringify(dumped);
    return `${name}: ${message}`;
  }
  return String(dumped);
}

function marshalJsonToQuickJs(
  vm: QuickJSContext,
  jsonParseFn: QuickJSHandle,
  value: unknown,
): QuickJSHandle {
  if (value === undefined) {
    return vm.undefined;
  }
  const serialized = JSON.stringify(value) ?? "null";
  const strHandle = vm.newString(serialized);
  const parsed = vm.callFunction(jsonParseFn, vm.undefined, strHandle);
  strHandle.dispose();
  if (parsed.error) {
    parsed.error.dispose();
    return vm.null;
  }
  return parsed.value;
}

export function executeCodeModeSandbox(
  input: ExecuteCodeModeSandboxInput,
): Effect.Effect<CodeModeSandboxOutcome> {
  return Effect.gen(function* () {
    const startedAt = Date.now();
    const logs: string[] = [];
    let logBytes = 0;

    const codeBytes = Buffer.byteLength(input.code, "utf8");
    if (codeBytes > CODE_MODE_MAX_CODE_BYTES) {
      return {
        ok: false as const,
        code: "code_too_large" as const,
        message: `Code size (${codeBytes} bytes) exceeds maximum allowed ${CODE_MODE_MAX_CODE_BYTES} bytes.`,
        logs,
        rpcCalls: 0,
        durationMs: Date.now() - startedAt,
      };
    }

    let transpiledJs: string;
    try {
      transpiledJs = transpileCodeModeSource(input.code);
    } catch (error) {
      return {
        ok: false as const,
        code: "code_invalid" as const,
        message: error instanceof Error ? error.message : String(error),
        logs,
        rpcCalls: 0,
        durationMs: Date.now() - startedAt,
      };
    }

    const timeoutMs = Math.min(
      CODE_MODE_MAX_TIMEOUT_MS,
      Math.max(250, Math.trunc(input.timeoutMs ?? CODE_MODE_DEFAULT_TIMEOUT_MS)),
    );
    const cpuSliceMs = Math.max(50, Math.trunc(input.cpuSliceMs ?? CODE_MODE_CPU_SLICE_MS));
    const memoryLimitBytes = input.memoryLimitBytes ?? CODE_MODE_MEMORY_LIMIT_BYTES;
    const maxRpcCalls = Math.max(
      1,
      Math.trunc(input.maxRpcCalls ?? CODE_MODE_DEFAULT_MAX_RPC_CALLS),
    );
    const maxConcurrency = Math.max(
      1,
      Math.trunc(input.maxConcurrency ?? CODE_MODE_DEFAULT_RPC_CONCURRENCY),
    );
    const wallDeadlineMs = startedAt + timeoutMs;

    const qjs = yield* Effect.promise(() => loadQuickJsSinglefileModule());

    return yield* Effect.acquireUseRelease(
      Effect.sync(() => {
        const runtime = qjs.newRuntime();
        runtime.setMemoryLimit(memoryLimitBytes);
        runtime.setMaxStackSize(CODE_MODE_MAX_STACK_BYTES);
        const vm = runtime.newContext();
        const pendingWave: PendingGuestRpc[] = [];
        const trackedHandles: QuickJSHandle[] = [];
        return { runtime, vm, pendingWave, trackedHandles, cpuInterrupted: false };
      }),
      (box) =>
        Effect.gen(function* () {
          const { runtime, vm, pendingWave, trackedHandles } = box;
          let rpcCalls = 0;

          const armCpuSlice = () => {
            const sliceDeadline = Math.min(wallDeadlineMs, Date.now() + cpuSliceMs);
            runtime.setInterruptHandler(() => {
              if (Date.now() > sliceDeadline) {
                box.cpuInterrupted = true;
                return true;
              }
              return false;
            });
          };

          const pumpPendingJobs = (): string | null => {
            armCpuSlice();
            while (runtime.hasPendingJob()) {
              const jobResult = runtime.executePendingJobs(64);
              if (jobResult.error) {
                const msg = formatQuickJsError(vm, jobResult.error);
                jobResult.error.dispose();
                return msg;
              }
            }
            return null;
          };

          const hostRpcFn = vm.newFunction("__saintHostRpc", (rootH, nsH, methodH, argsJsonH) => {
            const rootRaw = vm.getString(rootH);
            const root: "saint" | "connectors" = rootRaw === "connectors" ? "connectors" : "saint";
            const namespace = vm.getString(nsH);
            const method = vm.getString(methodH);
            const argsJson = vm.getString(argsJsonH);
            const deferred = vm.newPromise();
            pendingWave.push({ root, namespace, method, argsJson, deferred });
            return deferred.handle;
          });
          vm.setProp(vm.global, "__saintHostRpc", hostRpcFn);
          hostRpcFn.dispose();

          const hostLogFn = vm.newFunction("__saintHostLog", (levelH, textH) => {
            if (logBytes >= CODE_MODE_MAX_LOG_BYTES) return;
            const level = vm.getString(levelH);
            const text = vm.getString(textH);
            const line = level === "log" ? text : `[${level}] ${text}`;
            const remaining = CODE_MODE_MAX_LOG_BYTES - logBytes;
            const clipped = line.length <= remaining ? line : `${line.slice(0, remaining)}…`;
            logs.push(clipped);
            logBytes += clipped.length;
          });
          vm.setProp(vm.global, "__saintHostLog", hostLogFn);
          hostLogFn.dispose();
          const maxBufH = vm.newNumber(memoryLimitBytes);
          vm.setProp(vm.global, "__saintMaxBufferBytes", maxBufH);
          maxBufH.dispose();

          const boot = vm.evalCode(GUEST_BOOTSTRAP_SCRIPT, "saint://bootstrap.js");
          if (boot.error) {
            const msg = formatQuickJsError(vm, boot.error);
            boot.error.dispose();
            return {
              ok: false as const,
              code: "runtime_error" as const,
              message: `Bootstrap error: ${msg}`,
              logs,
              rpcCalls,
              durationMs: Date.now() - startedAt,
            };
          }
          boot.value.dispose();

          const jsonParseFn = vm.getProp(vm.global, "__saintJsonParse");
          trackedHandles.push(jsonParseFn);

          armCpuSlice();
          const userEval = vm.evalCode(
            `${transpiledJs}\n__saintUserMain(globalThis.__saintApi, globalThis.console);`,
            "saint://agent-script.js",
          );
          if (userEval.error) {
            const msg = formatQuickJsError(vm, userEval.error);
            userEval.error.dispose();
            const timedOut = Date.now() >= wallDeadlineMs;
            return {
              ok: false as const,
              code: timedOut
                ? ("execution_timeout" as const)
                : box.cpuInterrupted
                  ? ("cpu_limit_exceeded" as const)
                  : ("runtime_error" as const),
              message: box.cpuInterrupted
                ? `CPU slice limit (${cpuSliceMs}ms) exceeded while executing synchronous loop.`
                : msg,
              logs,
              rpcCalls,
              durationMs: Date.now() - startedAt,
            };
          }

          const topPromise = userEval.value;
          trackedHandles.push(topPromise);

          const initialJobErr = pumpPendingJobs();
          if (initialJobErr !== null) {
            return {
              ok: false as const,
              code: box.cpuInterrupted
                ? ("cpu_limit_exceeded" as const)
                : ("runtime_error" as const),
              message: initialJobErr,
              logs,
              rpcCalls,
              durationMs: Date.now() - startedAt,
            };
          }

          while (true) {
            const state = vm.getPromiseState(topPromise);
            if (state.type === "fulfilled") {
              const dumped: unknown = vm.dump(state.value);
              state.value.dispose();
              return {
                ok: true as const,
                value: dumped,
                logs,
                rpcCalls,
                durationMs: Date.now() - startedAt,
              };
            }
            if (state.type === "rejected") {
              const errText = formatQuickJsError(vm, state.error);
              state.error.dispose();
              const wasCpuInterrupt =
                box.cpuInterrupted || errText.toLowerCase().includes("interrupted");
              return {
                ok: false as const,
                code: wasCpuInterrupt
                  ? ("cpu_limit_exceeded" as const)
                  : ("runtime_error" as const),
                message: errText,
                logs,
                rpcCalls,
                durationMs: Date.now() - startedAt,
              };
            }

            if (pendingWave.length === 0) {
              return {
                ok: false as const,
                code: "deadlocked_promise" as const,
                message:
                  "Script awaited a Promise that never settled and has no pending API calls.",
                logs,
                rpcCalls,
                durationMs: Date.now() - startedAt,
              };
            }

            if (Date.now() >= wallDeadlineMs) {
              return {
                ok: false as const,
                code: "execution_timeout" as const,
                message: `Execution timed out after ${timeoutMs}ms.`,
                logs,
                rpcCalls,
                durationMs: Date.now() - startedAt,
              };
            }

            if (rpcCalls + pendingWave.length > maxRpcCalls) {
              return {
                ok: false as const,
                code: "rpc_budget_exceeded" as const,
                message: `Script queued ${rpcCalls + pendingWave.length} API calls, exceeding the per-execution limit of ${maxRpcCalls}. Narrow or batch queries.`,
                logs,
                rpcCalls,
                durationMs: Date.now() - startedAt,
              };
            }

            const wave = pendingWave.splice(0, pendingWave.length);
            rpcCalls += wave.length;
            const remainingMs = Math.max(50, wallDeadlineMs - Date.now());

            const waveOutcomes = yield* Effect.all(
              wave.map((item) =>
                Effect.gen(function* () {
                  let parsedArgs: Record<string, unknown> = {};
                  try {
                    const candidate: unknown = JSON.parse(item.argsJson);
                    if (
                      candidate !== null &&
                      typeof candidate === "object" &&
                      !Array.isArray(candidate)
                    ) {
                      parsedArgs = candidate as Record<string, unknown>;
                    }
                  } catch {
                    return {
                      item,
                      ok: false as const,
                      error: "Invalid JSON arguments passed to API call.",
                    };
                  }

                  return yield* input
                    .invokeRpc({
                      root: item.root,
                      namespace: item.namespace,
                      method: item.method,
                      args: parsedArgs,
                    })
                    .pipe(
                      Effect.map((result) => ({ item, ok: true as const, result })),
                      Effect.catch((err) =>
                        Effect.succeed({
                          item,
                          ok: false as const,
                          error: err instanceof Error ? err.message : String(err),
                        }),
                      ),
                    );
                }),
              ),
              { concurrency: maxConcurrency },
            ).pipe(Effect.timeoutOption(remainingMs));

            if (waveOutcomes._tag === "None") {
              for (const item of wave) {
                item.deferred.dispose();
              }
              return {
                ok: false as const,
                code: "execution_timeout" as const,
                message: `Execution timed out after ${timeoutMs}ms while awaiting API calls.`,
                logs,
                rpcCalls,
                durationMs: Date.now() - startedAt,
              };
            }

            for (const outcome of waveOutcomes.value) {
              if (outcome.ok) {
                const valueHandle = marshalJsonToQuickJs(vm, jsonParseFn, outcome.result);
                outcome.item.deferred.resolve(valueHandle);
                if (valueHandle !== vm.undefined && valueHandle !== vm.null) {
                  valueHandle.dispose();
                }
              } else {
                const errHandle = vm.newError(outcome.error);
                outcome.item.deferred.reject(errHandle);
                errHandle.dispose();
              }
            }

            const waveJobErr = pumpPendingJobs();
            if (waveJobErr !== null) {
              return {
                ok: false as const,
                code: box.cpuInterrupted
                  ? ("cpu_limit_exceeded" as const)
                  : ("runtime_error" as const),
                message: box.cpuInterrupted
                  ? `CPU slice limit (${cpuSliceMs}ms) exceeded after resuming async continuation.`
                  : waveJobErr,
                logs,
                rpcCalls,
                durationMs: Date.now() - startedAt,
              };
            }
          }
        }),
      (box) =>
        Effect.sync(() => {
          for (const pending of box.pendingWave) {
            try {
              pending.deferred.dispose();
            } catch {
              // Ignore already-disposed handle during teardown.
            }
          }
          box.pendingWave.length = 0;
          for (const handle of box.trackedHandles) {
            try {
              handle.dispose();
            } catch {
              // Ignore already-disposed handle during teardown.
            }
          }
          box.trackedHandles.length = 0;
          try {
            box.runtime.setInterruptHandler(() => false);
            box.vm.dispose();
          } catch {
            // Context already disposed.
          }
          try {
            box.runtime.dispose();
          } catch {
            // Runtime already disposed.
          }
        }),
    );
  });
}
