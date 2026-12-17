#!/usr/bin/env node
// FILE: build-server-sidecar.ts
// Purpose: Compiles `apps/server` (`@saint/cli`) into a standalone single-file executable
//          for Tauri v2 `externalBin` sidecar packaging via `bun build --compile` (Option 4A).
// Layer: Build / Packaging script

import { spawnSync } from "node:child_process";
import { copyFileSync, mkdirSync, rmSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const binariesDir = join(repoRoot, "apps/desktop-rust/binaries");

export function resolveBunCompileTarget(rustTriple: string): {
  readonly bunTarget: string;
  readonly platform: NodeJS.Platform;
  readonly arch: string;
} {
  switch (rustTriple.trim()) {
    case "x86_64-pc-windows-msvc":
    case "x86_64-pc-windows-gnu":
    case "x86_64-pc-windows-gnullvm":
      return { bunTarget: "bun-windows-x64", platform: "win32", arch: "x64" };
    case "aarch64-pc-windows-msvc":
    case "aarch64-pc-windows-gnu":
    case "aarch64-pc-windows-gnullvm":
      return { bunTarget: "bun-windows-arm64", platform: "win32", arch: "arm64" };
    case "aarch64-apple-darwin":
      return { bunTarget: "bun-darwin-arm64", platform: "darwin", arch: "arm64" };
    case "x86_64-apple-darwin":
      return { bunTarget: "bun-darwin-x64", platform: "darwin", arch: "x64" };
    case "x86_64-unknown-linux-gnu":
      return { bunTarget: "bun-linux-x64", platform: "linux", arch: "x64" };
    case "aarch64-unknown-linux-gnu":
      return { bunTarget: "bun-linux-arm64", platform: "linux", arch: "arm64" };
    default:
      throw new Error(`Unsupported Rust target triple for Bun sidecar: ${rustTriple}`);
  }
}

export function resolveTauriTargetTriple(
  platform: NodeJS.Platform = process.platform,
  arch: string = process.arch,
): string {
  if (platform === "win32") {
    return arch === "arm64" ? "aarch64-pc-windows-msvc" : "x86_64-pc-windows-msvc";
  }
  if (platform === "darwin") {
    return arch === "arm64" ? "aarch64-apple-darwin" : "x86_64-apple-darwin";
  }
  if (platform === "linux") {
    return arch === "arm64" ? "aarch64-unknown-linux-gnu" : "x86_64-unknown-linux-gnu";
  }
  throw new Error(`Unsupported platform/arch for Tauri sidecar: ${platform}/${arch}`);
}

export function resolveSidecarOutputPaths(
  outDir: string,
  platform: NodeJS.Platform = process.platform,
  arch: string = process.arch,
): {
  readonly tripleBinaryPath: string;
  readonly gnuBinaryPath: string | null;
  readonly gnullvmBinaryPath: string | null;
  readonly plainBinaryPath: string;
} {
  const ext = platform === "win32" ? ".exe" : "";
  const triple = resolveTauriTargetTriple(platform, arch);
  const gnuTriple =
    platform === "win32"
      ? arch === "arm64"
        ? "aarch64-pc-windows-gnu"
        : "x86_64-pc-windows-gnu"
      : null;
  const gnullvmTriple =
    platform === "win32"
      ? arch === "arm64"
        ? "aarch64-pc-windows-gnullvm"
        : "x86_64-pc-windows-gnullvm"
      : null;
  return {
    tripleBinaryPath: join(outDir, `saint-server-${triple}${ext}`),
    gnuBinaryPath: gnuTriple ? join(outDir, `saint-server-${gnuTriple}${ext}`) : null,
    gnullvmBinaryPath: gnullvmTriple ? join(outDir, `saint-server-${gnullvmTriple}${ext}`) : null,
    plainBinaryPath: join(outDir, `saint-server${ext}`),
  };
}

if (import.meta.main) {
  mkdirSync(binariesDir, { recursive: true });
  const targetFlagIndex = process.argv.indexOf("--target");
  const requestedTriple =
    (targetFlagIndex >= 0 ? process.argv[targetFlagIndex + 1] : undefined) ??
    process.env.TAURI_ENV_TARGET_TRIPLE?.trim();
  const resolvedTarget = requestedTriple ? resolveBunCompileTarget(requestedTriple) : undefined;
  const { tripleBinaryPath, gnuBinaryPath, gnullvmBinaryPath, plainBinaryPath } =
    resolveSidecarOutputPaths(
      binariesDir,
      resolvedTarget?.platform ?? process.platform,
      resolvedTarget?.arch ?? process.arch,
    );

  const targetTriple = requestedTriple ?? resolveTauriTargetTriple();
  const ext = (resolvedTarget?.platform ?? process.platform) === "win32" ? ".exe" : "";
  const cargoArgs = ["build", "--release", "-p", "saint-server"];
  if (requestedTriple) {
    cargoArgs.push("--target", requestedTriple);
  }
  console.log(`[build-server-sidecar] Compiling native Rust saint-server (${targetTriple})`);
  const cargo = spawnSync("cargo", cargoArgs, { cwd: repoRoot, stdio: "inherit" });
  if (cargo.status !== 0) {
    console.error("[build-server-sidecar] cargo build failed with status", cargo.status);
    process.exit(cargo.status ?? 1);
  }
  const builtBinary = requestedTriple
    ? join(repoRoot, "target", requestedTriple, "release", `saint-server${ext}`)
    : join(repoRoot, "target", "release", `saint-server${ext}`);
  // Unlink first: overwriting a sidecar that is still running fails with ETXTBSY on Linux.
  const replaceBinary = (destination: string) => {
    rmSync(destination, { force: true });
    copyFileSync(builtBinary, destination);
  };
  replaceBinary(tripleBinaryPath);
  if (gnuBinaryPath) replaceBinary(gnuBinaryPath);
  if (gnullvmBinaryPath) replaceBinary(gnullvmBinaryPath);
  replaceBinary(plainBinaryPath);
  console.log(`[build-server-sidecar] Sidecar ready: ${tripleBinaryPath}`);
}
