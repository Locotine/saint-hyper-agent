#!/usr/bin/env bun
// FILE: stage-remote-install.ts
// Purpose: Stages what the desktop uploads to a Remote SSH host into
//          `apps/desktop-rust/resources/remote-install/`: deterministic multi-arch
//          native Rust `saint-server` bundles (`bundle-<os>-<arch>.tar.gz`), an
//          empty placeholder `deps.tar.gz`, and `identity.json` (`runtime: "rust"`,
//          `targets` with `sha256` + `binSha256`, `releaseBaseUrl`).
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

interface RemoteTargetSpec {
  readonly platform: string;
  readonly rustTriple: string;
}

const REMOTE_TARGETS: readonly RemoteTargetSpec[] = [
  { platform: "linux-x64", rustTriple: "x86_64-unknown-linux-gnu" },
  { platform: "linux-arm64", rustTriple: "aarch64-unknown-linux-gnu" },
  { platform: "darwin-arm64", rustTriple: "aarch64-apple-darwin" },
  { platform: "darwin-x64", rustTriple: "x86_64-apple-darwin" },
];

const repoRoot = Path.resolve(import.meta.dirname, "../../..");
const outDir = Path.join(repoRoot, "apps/desktop-rust/resources/remote-install");
const readJson = (path: string) => JSON.parse(FS.readFileSync(path, "utf8"));

function hostPosixPlatform(): string | null {
  const os =
    process.platform === "linux" ? "linux" : process.platform === "darwin" ? "darwin" : null;
  if (!os) return null;
  const arch = process.arch === "x64" ? "x64" : process.arch === "arm64" ? "arm64" : null;
  return arch ? `${os}-${arch}` : null;
}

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
  const mtime = 0;
  const chunks: Buffer[] = [];
  for (const entry of entries) {
    chunks.push(tarHeader(entry.path, entry.contents.length, mtime, entry.mode), entry.contents);
    const pad = (512 - (entry.contents.length % 512)) % 512;
    if (pad > 0) chunks.push(Buffer.alloc(pad, 0));
  }
  chunks.push(Buffer.alloc(1024, 0));
  const gz = Buffer.from(Zlib.gzipSync(Buffer.concat(chunks), { level: 9 }));
  // Zero gzip header mtime (bytes 4..7) and normalize OS byte (byte 9 = Unix) for determinism.
  if (gz.length >= 10 && gz[0] === 0x1f && gz[1] === 0x8b) {
    gz.writeUInt32LE(0, 4);
    gz[9] = 3;
  }
  return gz;
}

function resolveTargetBinary(spec: RemoteTargetSpec, currentHost: string | null): string | null {
  const extraDir = process.env.SAINT_REMOTE_BINARIES_DIR?.trim();
  const candidates: string[] = [];
  if (extraDir) {
    candidates.push(
      Path.join(extraDir, `saint-server-${spec.platform}`),
      Path.join(extraDir, spec.platform, "saint-server"),
      Path.join(extraDir, `saint-server-${spec.rustTriple}`),
    );
  }
  candidates.push(Path.join(repoRoot, "target", spec.rustTriple, "release", "saint-server"));
  if (currentHost === spec.platform) {
    candidates.push(
      Path.join(repoRoot, "target/release/saint-server"),
      Path.join(repoRoot, "target/debug/saint-server"),
    );
  }
  candidates.push(
    Path.join(repoRoot, "apps/desktop-rust/binaries", `saint-server-${spec.rustTriple}`),
  );
  if (currentHost === spec.platform) {
    candidates.push(Path.join(repoRoot, "apps/desktop-rust/binaries/saint-server"));
  }
  for (const candidate of candidates) {
    if (FS.existsSync(candidate) && FS.statSync(candidate).isFile()) {
      return candidate;
    }
  }
  return null;
}

const currentHost = hostPosixPlatform();
const appVersion: string = readJson(
  Path.join(repoRoot, "apps/desktop-rust/tauri.conf.json"),
).version;
const releaseBaseUrl =
  process.env.SAINT_REMOTE_RELEASE_BASE_URL?.trim() ||
  `https://github.com/Locotine/saint-hyper-agent/releases/download/v${appVersion}`;

const staged: Array<{
  platform: string;
  file: string;
  source: string;
  archive: Buffer;
  archiveSha256: string;
  binSha256: string;
  sizeBytes: number;
}> = [];

for (const spec of REMOTE_TARGETS) {
  const binPath = resolveTargetBinary(spec, currentHost);
  if (!binPath) continue;
  const binContents = FS.readFileSync(binPath);
  const archive = tarGz([{ path: "bin/saint-server", contents: binContents, mode: 0o755 }]);
  const archiveSha256 = Crypto.createHash("sha256").update(archive).digest("hex");
  const binSha256 = Crypto.createHash("sha256").update(binContents).digest("hex");
  staged.push({
    platform: spec.platform,
    file: `bundle-${spec.platform}.tar.gz`,
    source: Path.relative(repoRoot, binPath) || binPath,
    archive,
    archiveSha256,
    binSha256,
    sizeBytes: binContents.length,
  });
}

if (staged.length === 0 && !process.argv.includes("--optional") && process.platform !== "win32") {
  throw new Error(
    "No native Rust saint-server binary found for any POSIX remote target. Run `cargo build --release -p saint-server` first.",
  );
}

const combinedHash = Crypto.createHash("sha256");
if (staged.length > 0) {
  for (const item of staged) {
    combinedHash.update(item.platform).update("\0").update(item.binSha256).update("\0");
  }
} else {
  combinedHash.update(`release-only-${appVersion}`);
}
const bundleDigest = combinedHash.digest("hex");
const emptyDepsArchive = tarGz([]);
const depsSha = Crypto.createHash("sha256").update(emptyDepsArchive).digest("hex");

FS.rmSync(outDir, { recursive: true, force: true });
FS.mkdirSync(outDir, { recursive: true });

const targets: Record<string, { file: string; sha256: string; binSha256: string }> = {};
for (const item of staged) {
  FS.writeFileSync(Path.join(outDir, item.file), item.archive);
  targets[item.platform] = {
    file: item.file,
    sha256: item.archiveSha256,
    binSha256: item.binSha256,
  };
}
FS.writeFileSync(Path.join(outDir, "deps.tar.gz"), emptyDepsArchive);

const identity = {
  runtime: "rust",
  version: `${appVersion}-${bundleDigest.slice(0, 12)}`,
  depsHash: depsSha.slice(0, 12),
  targets,
  releaseBaseUrl,
  wsProtocol: {
    epoch: WS_PROTOCOL_EPOCH,
    minRevision: WS_PROTOCOL_MIN_REVISION,
    maxRevision: WS_PROTOCOL_MAX_REVISION,
    requiredCapabilities: [...WS_CLIENT_REQUIRED_CAPABILITIES],
  },
};
FS.writeFileSync(Path.join(outDir, "identity.json"), `${JSON.stringify(identity, null, 2)}\n`);

const summary =
  staged.length > 0
    ? staged
        .map(
          (item) =>
            `${item.platform} (${(item.sizeBytes / (1024 * 1024)).toFixed(1)} MiB -> ${(item.archive.length / (1024 * 1024)).toFixed(1)} MiB, from ${item.source})`,
        )
        .join(", ")
    : "release-download-only (no local POSIX binary)";
console.log(
  `[remote-install] staged native Rust saint-server ${identity.version} [${summary}] in ${outDir}`,
);
