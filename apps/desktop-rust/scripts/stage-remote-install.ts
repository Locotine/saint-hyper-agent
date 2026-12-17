#!/usr/bin/env bun
// FILE: stage-remote-install.ts
// Purpose: Stages what the desktop uploads to a Remote SSH host into
//          `apps/desktop-rust/resources/remote-install/`: the native Rust `saint-server`
//          binary as a gzipped tar (`bundle.tar.gz`), an empty placeholder `deps.tar.gz`,
//          and `identity.json` (`runtime: "rust"`).
// Layer: Build / Packaging script

import * as Crypto from "node:crypto";
import * as FS from "node:fs";
import * as Path from "node:path";
import * as Zlib from "node:zlib";

import {
  WS_CLIENT_REQUIRED_CAPABILITIES,
  WS_PROTOCOL_EPOCH,
  WS_PROTOCOL_MAX_REVISION,
  WS_PROTOCOL_MIN_REVISION,
} from "@saint/contracts";

interface Entry {
  readonly path: string;
  readonly contents: Buffer;
  readonly mode: number;
}

const repoRoot = Path.resolve(import.meta.dirname, "../../..");
const outDir = Path.join(repoRoot, "apps/desktop-rust/resources/remote-install");
const readJson = (path: string) => JSON.parse(FS.readFileSync(path, "utf8"));

function tarHeader(path: string, size: number, mtime: number, mode: number): Buffer {
  const header = Buffer.alloc(512, 0);
  let name = path;
  let prefix = "";
  if (Buffer.byteLength(path) > 100) {
    const cut = [...path.matchAll(/\//gu)]
      .map((m) => m.index)
      .find(
        (i) =>
          Buffer.byteLength(path.slice(0, i)) <= 155 && Buffer.byteLength(path.slice(i + 1)) <= 100,
      );
    if (cut === undefined) {
      throw new Error(`Path is too long for the remote install archive: ${path}`);
    }
    prefix = path.slice(0, cut);
    name = path.slice(cut + 1);
  }
  const octal = (offset: number, length: number, value: number) =>
    header.write(`${value.toString(8).padStart(length - 1, "0")}\0`, offset, length, "ascii");
  header.write(name, 0, 100, "utf8");
  octal(100, 8, mode);
  octal(108, 8, 0);
  octal(116, 8, 0);
  octal(124, 12, size);
  octal(136, 12, mtime);
  header.fill(0x20, 148, 156);
  header.write("0", 156, 1, "ascii");
  header.write("ustar\0", 257, 6, "ascii");
  header.write("00", 263, 2, "ascii");
  header.write(prefix, 345, 155, "utf8");
  let checksum = 0;
  for (const byte of header) checksum += byte;
  header.write(`${checksum.toString(8).padStart(6, "0")}\0 `, 148, 8, "ascii");
  return header;
}

function tarGz(entries: readonly Entry[]): Buffer {
  const mtime = Math.floor(Date.now() / 1000);
  const chunks: Buffer[] = [];
  for (const entry of entries) {
    chunks.push(tarHeader(entry.path, entry.contents.length, mtime, entry.mode), entry.contents);
    const pad = (512 - (entry.contents.length % 512)) % 512;
    if (pad > 0) chunks.push(Buffer.alloc(pad, 0));
  }
  chunks.push(Buffer.alloc(1024, 0));
  return Zlib.gzipSync(Buffer.concat(chunks));
}

function resolveRustServerBinary(): string | null {
  const ext = process.platform === "win32" ? ".exe" : "";
  const candidates = [
    Path.join(repoRoot, "target/release", `saint-server${ext}`),
    Path.join(repoRoot, "target/debug", `saint-server${ext}`),
    Path.join(repoRoot, "apps/desktop-rust/binaries", `saint-server${ext}`),
  ];
  for (const c of candidates) {
    if (FS.existsSync(c)) return c;
  }
  return null;
}

const serverBin = resolveRustServerBinary();
if (!serverBin) {
  if (process.argv.includes("--optional")) {
    console.warn("[remote-install] skipped: no native Rust saint-server binary found");
    process.exit(0);
  }
  throw new Error(
    "The native Rust saint-server binary is missing. Run `cargo build --release -p saint-server` first.",
  );
}

const binContents = FS.readFileSync(serverBin);
const entries: Entry[] = [{ path: "bin/saint-server", contents: binContents, mode: 0o755 }];

const bundleHash = Crypto.createHash("sha256")
  .update("bin/saint-server\0")
  .update(binContents)
  .digest("hex");
const emptyDepsArchive = tarGz([]);
const depsSha = Crypto.createHash("sha256").update(emptyDepsArchive).digest("hex");
const appVersion = readJson(Path.join(repoRoot, "apps/desktop-rust/tauri.conf.json")).version;

FS.rmSync(outDir, { recursive: true, force: true });
FS.mkdirSync(outDir, { recursive: true });
FS.writeFileSync(Path.join(outDir, "bundle.tar.gz"), tarGz(entries));
FS.writeFileSync(Path.join(outDir, "deps.tar.gz"), emptyDepsArchive);

const identity = {
  runtime: "rust",
  version: `${appVersion}-${bundleHash.slice(0, 12)}`,
  depsHash: depsSha.slice(0, 12),
  wsProtocol: {
    epoch: WS_PROTOCOL_EPOCH,
    minRevision: WS_PROTOCOL_MIN_REVISION,
    maxRevision: WS_PROTOCOL_MAX_REVISION,
    requiredCapabilities: [...WS_CLIENT_REQUIRED_CAPABILITIES],
  },
};
FS.writeFileSync(Path.join(outDir, "identity.json"), `${JSON.stringify(identity, null, 2)}\n`);
console.log(
  `[remote-install] staged native Rust saint-server ${identity.version} (${(binContents.length / (1024 * 1024)).toFixed(1)} MiB) in ${outDir}`,
);
