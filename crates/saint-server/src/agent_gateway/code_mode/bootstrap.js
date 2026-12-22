// Builds the guest's `api` and `console` around the two host functions, then returns the
// function the host settles API calls with (TypeScript `GUEST_BOOTSTRAP_SCRIPT`).
(() => {
  const hostRpc = globalThis.__saintHostRpc;
  const hostLog = globalThis.__saintHostLog;
  delete globalThis.__saintHostRpc;
  delete globalThis.__saintHostLog;
  delete globalThis.SharedArrayBuffer;

  const jsonParse = JSON.parse;
  const jsonStringify = JSON.stringify;
  const pending = Object.create(null);
  let nextId = 0;

  const rawRpc = (root, ns, method, argsJson) =>
    new Promise((resolve, reject) => {
      const id = nextId++;
      pending[id] = { resolve, reject };
      hostRpc(id, root, ns, method, argsJson);
    });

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
      if (/^(saint|browser|device|computer)_/.test(prop)) {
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
            throw new TypeError(
              "api.connectors.call(serverName, toolName, args) requires string serverName and toolName.",
            );
          }
          return rawRpc("connectors", serverName, toolName, normalizeArgs(args));
        };
      }
      return makeNamespaceProxy("connectors", prop);
    },
  });

  const formatPart = (item) => {
    if (typeof item === "string") return item;
    try {
      return jsonStringify(item) ?? String(item);
    } catch {
      return String(item);
    }
  };
  const makeLogger =
    (level) =>
    (...parts) =>
      hostLog(level, parts.map(formatPart).join(" "));

  globalThis.console = Object.freeze({
    log: makeLogger("log"),
    info: makeLogger("info"),
    warn: makeLogger("warn"),
    error: makeLogger("error"),
    debug: makeLogger("debug"),
  });
  globalThis.__saintApi = Object.freeze({ saint: saintRoot, connectors: connectorsRoot });

  return (id, ok, payload) => {
    const call = pending[id];
    delete pending[id];
    if (!ok) call.reject(new Error(payload));
    else call.resolve(payload === undefined ? undefined : jsonParse(payload));
  };
})();
