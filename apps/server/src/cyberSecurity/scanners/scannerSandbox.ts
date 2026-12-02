// FILE: scannerSandbox.ts
// Purpose: OS sandbox launcher (bwrap on Linux, sandbox-exec on macOS) for Cyber Security
//          scanner subprocesses: project mounted read-only, credentials masked, network isolated
//          with optional Unix-socket loopback relay. Windows runs without an OS sandbox.
// Layer: Server cyber security scanners

import { existsSync, lstatSync, readdirSync, readlinkSync, statSync } from "node:fs";
import path from "node:path";

import type { ProcessSandboxLauncher } from "@saint/shared/platformProcess";

import { resolveExecutable } from "../../executableLookup.ts";

export type SandboxKind = "bwrap" | "sandbox-exec" | null;

export function detectSandbox(platform = process.platform): SandboxKind {
  if (platform === "darwin") return resolveExecutable("sandbox-exec") ? "sandbox-exec" : null;
  if (platform === "linux") return resolveExecutable("bwrap") ? "bwrap" : null;
  return null;
}

const SANDBOX_MASKED_DIRS = [
  ".ssh",
  ".aws",
  ".config/gh",
  ".config/gcloud",
  ".saint",
  ".saint-beta",
  ".gnupg",
  ".docker",
  ".kube",
];
const MACOS_KEYCHAINS = "Library/Keychains";
const MACOS_ALLOWED_UNIX_SOCKETS = [
  "/private/var/run/mDNSResponder",
  "/var/run/mDNSResponder",
  "/private/var/run/syslog",
  "/var/run/syslog",
] as const;
const WRITABLE_HOME_DIRS = [".cache", ".bun", ".npm", ".cargo/registry"];

export interface DecoyFile {
  readonly source: string;
  readonly target: string;
}

/** A loopback TCP port bridged across the sandbox boundary through a Unix socket. */
export interface RelayedPort {
  readonly port: number;
  readonly socketPath: string;
  readonly direction: "out" | "in";
}

export interface SandboxSpec {
  readonly kind: Exclude<SandboxKind, null>;
  readonly home: string;
  readonly cwd: string;
  readonly sessionDir: string;
  readonly writable: ReadonlyArray<string>;
  readonly readOnly: ReadonlyArray<string>;
  readonly decoys: ReadonlyArray<DecoyFile>;
  readonly ports: ReadonlyArray<RelayedPort>;
  readonly relay?: { readonly command: string; readonly args: ReadonlyArray<string> } | null;
}

function bwrapHomeMounts(home: string, decoys: ReadonlyArray<DecoyFile>): string[] {
  const args: string[] = ["--tmpfs", home];
  const mountChildren = (relativeDir: string) => {
    const absolute = path.join(home, relativeDir);
    let entries: string[];
    try {
      entries = readdirSync(absolute);
    } catch {
      return;
    }
    for (const entry of entries) {
      const relative = path.join(relativeDir, entry);
      const source = path.join(home, relative);
      if (SANDBOX_MASKED_DIRS.includes(relative)) continue;
      if (SANDBOX_MASKED_DIRS.some((masked) => masked.startsWith(`${relative}/`))) {
        args.push("--dir", source);
        mountChildren(relative);
        continue;
      }
      try {
        const stat = lstatSync(source);
        if (stat.nlink === 0) {
          continue;
        }
        if (stat.isSymbolicLink()) {
          args.push("--symlink", readlinkSync(source), source);
          continue;
        }
      } catch {
        continue;
      }
      args.push("--ro-bind-try", source, source);
    }
  };
  mountChildren("");
  for (const decoy of decoys) {
    args.push("--ro-bind", decoy.source, path.join(home, decoy.target));
  }
  return args;
}

const seatbeltString = (value: string) => `"${value.replace(/\\/g, "\\\\").replace(/"/g, '\\"')}"`;
const seatbeltPaths = (filter: "subpath" | "literal", paths: ReadonlyArray<string>) =>
  paths.map((value) => `(${filter} ${seatbeltString(value)})`).join(" ");

const isDirectory = (target: string) => {
  try {
    return statSync(target).isDirectory();
  } catch {
    return false;
  }
};

const seatbeltReadOnlyRule = (paths: ReadonlyArray<string>) => {
  const folders = paths.filter(isDirectory);
  const rest = paths.filter((target) => !folders.includes(target));
  return [seatbeltPaths("subpath", folders), seatbeltPaths("literal", rest)]
    .filter(Boolean)
    .join(" ");
};

/** The launcher argv; the scanner command to sandbox is appended to `args`. */
export function sandboxLauncher(spec: SandboxSpec): ProcessSandboxLauncher {
  const tmp = path.join(spec.sessionDir, "tmp");
  const writable = [
    spec.cwd,
    spec.sessionDir,
    ...spec.writable,
    ...WRITABLE_HOME_DIRS.map((dir) => path.join(spec.home, dir)),
  ].filter((dir, index, all) => existsSync(dir) && all.indexOf(dir) === index);
  if (spec.kind === "bwrap") {
    const outside = spec.ports.filter((port) => port.direction === "out");
    const inside = spec.ports.filter((port) => port.direction === "in");
    const relayDir = spec.ports[0] ? path.dirname(spec.ports[0].socketPath) : null;
    return {
      command: "bwrap",
      args: [
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
        ...bwrapHomeMounts(spec.home, spec.decoys),
        ...writable.flatMap((dir) => ["--bind", dir, dir]),
        ...(relayDir ? ["--bind", relayDir, relayDir] : []),
        ...(spec.relay && path.isAbsolute(spec.relay.command)
          ? ["--ro-bind-try", path.dirname(spec.relay.command), path.dirname(spec.relay.command)]
          : []),
        ...(spec.relay?.args ?? [])
          .filter((arg) => path.isAbsolute(arg) && existsSync(arg))
          .flatMap((file) => ["--ro-bind", file, file]),
        ...spec.readOnly.filter(existsSync).flatMap((file) => ["--ro-bind", file, file]),
        "--unshare-net",
        "--die-with-parent",
        "--setenv",
        "TMPDIR",
        tmp,
        "--chdir",
        spec.cwd,
        ...(spec.relay && spec.ports.length > 0
          ? [
              "--setenv",
              "ELECTRON_RUN_AS_NODE",
              "1",
              spec.relay.command,
              ...spec.relay.args,
              JSON.stringify({
                out: outside.map(({ port, socketPath }) => ({ port, socketPath })),
                in: inside.map(({ port, socketPath }) => ({ port, socketPath })),
              }),
              "--",
            ]
          : []),
      ],
    };
  }
  const masked = [...SANDBOX_MASKED_DIRS, MACOS_KEYCHAINS].map((dir) => path.join(spec.home, dir));
  const profile = [
    "(version 1)",
    "(allow default)",
    "(deny file-write*)",
    `(allow file-write* ${seatbeltPaths("subpath", [...writable, "/private/tmp", "/private/var/folders"])} (literal "/dev/null") (regex #"^/dev/tty"))`,
    `(deny file-read* file-write* ${seatbeltPaths("subpath", masked)})`,
    `(allow file-read* file-write* ${seatbeltPaths("subpath", [spec.sessionDir, ...spec.writable])})`,
    ...(spec.readOnly.length > 0
      ? [
          `(allow file-read* ${seatbeltReadOnlyRule(spec.readOnly)})`,
          `(deny file-write* ${seatbeltReadOnlyRule(spec.readOnly)})`,
        ]
      : []),
    "(deny network*)",
    `(allow network* (remote unix-socket ${seatbeltPaths("literal", MACOS_ALLOWED_UNIX_SOCKETS)} (subpath ${seatbeltString(spec.sessionDir)})))`,
    ...spec.ports.map((port) =>
      port.direction === "out"
        ? `(allow network-outbound (remote ip "localhost:${port.port}"))`
        : `(allow network-bind network-inbound (local ip "localhost:${port.port}"))`,
    ),
  ].join("\n");
  return { command: "sandbox-exec", args: ["-p", profile] };
}

/** Runs inside the bwrap network namespace: bridges loopback ports to Unix sockets, then runs the command. */
export const SANDBOX_RELAY_SCRIPT = `// Saint scanner sandbox relay (generated file, do not edit).
import net from "node:net";
import { spawn } from "node:child_process";
const [spec, sep, command, ...args] = process.argv.slice(2);
if (sep !== "--" || !command) { console.error("saint relay: bad arguments"); process.exit(2); }
const { out = [], in: inbound = [] } = JSON.parse(spec);
const pipe = (a, b) => { a.pipe(b); b.pipe(a); a.on("error", () => b.destroy()); b.on("error", () => a.destroy()); };
const listening = [
  ...out.map(({ port, socketPath }) => new Promise((resolve, reject) =>
    net.createServer((client) => pipe(client, net.connect(socketPath)))
      .once("error", reject).listen(port, "127.0.0.1", resolve))),
  ...inbound.map(({ port, socketPath }) => new Promise((resolve, reject) =>
    net.createServer((client) => pipe(client, net.connect(port, "127.0.0.1")))
      .once("error", reject).listen(socketPath, resolve))),
];
await Promise.all(listening);
delete process.env.ELECTRON_RUN_AS_NODE;
const child = spawn(command, args, { stdio: "inherit" });
for (const signal of ["SIGTERM", "SIGINT", "SIGHUP"]) process.on(signal, () => child.kill(signal));
child.on("error", (error) => { console.error("saint relay: " + error.message); process.exit(127); });
child.on("exit", (code, signal) => process.exit(code ?? (signal ? 128 : 1)));
`;

export function proxyEnv(url: string): Record<string, string> {
  return {
    HTTPS_PROXY: url,
    HTTP_PROXY: url,
    https_proxy: url,
    http_proxy: url,
    NO_PROXY: "localhost,127.0.0.1,::1",
    no_proxy: "localhost,127.0.0.1,::1",
  };
}
