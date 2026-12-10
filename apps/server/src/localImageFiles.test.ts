import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { afterEach, describe, it } from "vitest";

import { resolveCodexHomeOverlayAccountSegment } from "./codexHomePaths.ts";
import { resolveAllowedLocalPreviewFile } from "./localImageFiles.ts";

const tempDirs: string[] = [];

function makeTempDir(prefix: string): string {
  const directory = mkdtempSync(path.join(os.tmpdir(), prefix));
  tempDirs.push(directory);
  return directory;
}

afterEach(() => {
  for (const directory of tempDirs.splice(0)) {
    rmSync(directory, { recursive: true, force: true });
  }
});

describe("resolveAllowedLocalPreviewFile", () => {
  it("does not fall back to ambient Codex homes when the allowlist is intentionally empty", async () => {
    const fakeRoot = path.join(
      process.cwd(),
      `.test-codex-empty-allowlist-${process.pid}-${Date.now()}`,
    );
    const codexHome = path.join(fakeRoot, ".codex-disabled");
    const imageDir = path.join(codexHome, "generated_images", "provider-thread");
    const imagePath = path.join(imageDir, "call.png");
    mkdirSync(imageDir, { recursive: true });
    writeFileSync(imagePath, Buffer.from([0x89, 0x50, 0x4e, 0x47]));
    const previousCodexHome = process.env.CODEX_HOME;
    process.env.CODEX_HOME = codexHome;
    try {
      const result = await resolveAllowedLocalPreviewFile({
        requestedPath: imagePath,
        cwd: null,
        codexHomePaths: [],
      });

      assert.equal(result, null);
    } finally {
      if (previousCodexHome === undefined) {
        delete process.env.CODEX_HOME;
      } else {
        process.env.CODEX_HOME = previousCodexHome;
      }
      rmSync(fakeRoot, { recursive: true, force: true });
    }
  });

  it("allows images written to the SAINT_HOME codex-home-overlay generated_images root", async () => {
    // Codex app-server is launched with CODEX_HOME pointing at a Saint overlay
    // directory (see resolveSaintCodexHomeOverlayPath). Generated images therefore
    // live under <SAINT_HOME>/codex-home-overlay/generated_images/<thread>/<call>.png,
    // which sits outside both the user's `~/.codex` source home and any workspace
    // root. The allowlist must still serve them.
    //
    // We anchor the fake homes inside the worktree (process.cwd() resolves to
    // apps/server/ when vitest runs) so neither path falls under os.tmpdir(); that
    // way only the overlay candidate can satisfy the allowlist.
    const fakeRoot = path.join(process.cwd(), `.test-codex-overlay-${process.pid}-${Date.now()}`);
    const sourceHome = path.join(fakeRoot, "source", ".codex");
    const saintHome = path.join(fakeRoot, "saint", "runtime");
    const overlayImageDir = path.join(
      saintHome,
      "codex-home-overlay",
      "generated_images",
      "thread-overlay",
    );
    const imagePath = path.join(overlayImageDir, "call.png");
    mkdirSync(overlayImageDir, { recursive: true });
    writeFileSync(imagePath, Buffer.from([0x89, 0x50, 0x4e, 0x47]));

    const previousSaintHome = process.env.SAINT_HOME;
    process.env.SAINT_HOME = saintHome;
    try {
      const result = await resolveAllowedLocalPreviewFile({
        requestedPath: imagePath,
        cwd: null,
        codexHomePath: sourceHome,
      });

      assert.equal(result?.path, realpathSync(imagePath));
    } finally {
      if (previousSaintHome === undefined) {
        delete process.env.SAINT_HOME;
      } else {
        process.env.SAINT_HOME = previousSaintHome;
      }
      rmSync(fakeRoot, { recursive: true, force: true });
    }
  });

  it("rejects generated images from sibling Codex account overlays", async () => {
    const fakeRoot = path.join(
      process.cwd(),
      `.test-codex-account-overlay-${process.pid}-${Date.now()}`,
    );
    const sourceHome = path.join(fakeRoot, "source", ".codex");
    const saintHome = path.join(fakeRoot, "saint", "runtime");
    const siblingImageDir = path.join(
      saintHome,
      "codex-home-overlay",
      "accounts",
      "work-account",
      "generated_images",
      "thread-work",
    );
    const imagePath = path.join(siblingImageDir, "call.png");
    mkdirSync(siblingImageDir, { recursive: true });
    writeFileSync(imagePath, Buffer.from([0x89, 0x50, 0x4e, 0x47]));

    const previousSaintHome = process.env.SAINT_HOME;
    process.env.SAINT_HOME = saintHome;
    try {
      const result = await resolveAllowedLocalPreviewFile({
        requestedPath: imagePath,
        cwd: null,
        codexHomePath: sourceHome,
      });

      assert.equal(result, null);
    } finally {
      if (previousSaintHome === undefined) {
        delete process.env.SAINT_HOME;
      } else {
        process.env.SAINT_HOME = previousSaintHome;
      }
      rmSync(fakeRoot, { recursive: true, force: true });
    }
  });

  it("rejects generated_images roots that symlink outside the configured Codex home", async () => {
    if (process.platform === "win32") return;
    const fakeRoot = path.join(
      process.cwd(),
      `.test-codex-symlinked-images-${process.pid}-${Date.now()}`,
    );
    tempDirs.push(fakeRoot);
    const codexHome = path.join(fakeRoot, "codex-home");
    const outsideRoot = path.join(fakeRoot, "outside");
    const imagePath = path.join(outsideRoot, "thread", "call.png");
    mkdirSync(path.dirname(imagePath), { recursive: true });
    mkdirSync(codexHome, { recursive: true });
    writeFileSync(imagePath, Buffer.from([0x89, 0x50, 0x4e, 0x47]));
    symlinkSync(outsideRoot, path.join(codexHome, "generated_images"), "dir");

    const result = await resolveAllowedLocalPreviewFile({
      requestedPath: imagePath,
      cwd: null,
      codexHomePaths: [codexHome],
    });

    assert.equal(result, null);
  });

  it("allows generated images from the configured Codex account overlay", async () => {
    const fakeRoot = path.join(
      process.cwd(),
      `.test-codex-configured-account-overlay-${process.pid}-${Date.now()}`,
    );
    const sourceHome = path.join(fakeRoot, "source", ".codex-work");
    const shadowHome = path.join(fakeRoot, "shadow", ".codex-work-auth");
    const saintHome = path.join(fakeRoot, "saint", "runtime");
    const accountSegment = resolveCodexHomeOverlayAccountSegment({
      homePath: sourceHome,
      shadowHomePath: shadowHome,
      accountId: "work",
    });
    assert.ok(accountSegment, "expected an account overlay segment");
    const imageDir = path.join(
      saintHome,
      "codex-home-overlay",
      "accounts",
      accountSegment,
      "generated_images",
      "thread-work",
    );
    const imagePath = path.join(imageDir, "call.png");
    mkdirSync(imageDir, { recursive: true });
    writeFileSync(imagePath, Buffer.from([0x89, 0x50, 0x4e, 0x47]));

    const previousSaintHome = process.env.SAINT_HOME;
    process.env.SAINT_HOME = saintHome;
    try {
      const result = await resolveAllowedLocalPreviewFile({
        requestedPath: imagePath,
        cwd: null,
        codexHomePaths: [
          {
            homePath: sourceHome,
            shadowHomePath: shadowHome,
            accountId: "work",
          },
        ],
      });

      assert.equal(result?.path, realpathSync(imagePath));
    } finally {
      if (previousSaintHome === undefined) {
        delete process.env.SAINT_HOME;
      } else {
        process.env.SAINT_HOME = previousSaintHome;
      }
      rmSync(fakeRoot, { recursive: true, force: true });
    }
  });

  it("allows PDFs inside dot-prefixed workspace directories", async () => {
    const workspace = makeTempDir("saint-pdf-workspace-");
    writeFileSync(path.join(workspace, ".git"), "gitdir: .git");
    const pdfPath = path.join(workspace, "..assets", "spec.pdf");
    mkdirSync(path.dirname(pdfPath), { recursive: true });
    writeFileSync(pdfPath, Buffer.from("%PDF-1.4"));

    const result = await resolveAllowedLocalPreviewFile({
      requestedPath: pdfPath,
      cwd: workspace,
    });

    assert.equal(result?.path, realpathSync(pdfPath));
    assert.equal(result?.fileName, "spec.pdf");
    assert.equal(result?.sizeBytes, 8);
  });

  it("allows PDFs inside a per-thread scratch workspace without a cwd", async () => {
    // Sessions that start before a project workspace exists run in
    // <tmpdir>/saint-codex-workspaces/<threadId>; files agents create there
    // are workspace-equivalent, so documents must be servable from that root.
    const scratchRoot = path.join(os.tmpdir(), "saint-codex-workspaces");
    const threadDir = path.join(scratchRoot, `test-thread-${process.pid}-${Date.now()}`);
    const pdfPath = path.join(threadDir, "viewer-test.pdf");
    mkdirSync(threadDir, { recursive: true });
    writeFileSync(pdfPath, Buffer.from("%PDF-1.4"));
    try {
      const result = await resolveAllowedLocalPreviewFile({
        requestedPath: pdfPath,
        cwd: null,
      });

      assert.equal(result?.path, realpathSync(pdfPath));
      assert.equal(result?.fileName, "viewer-test.pdf");
      assert.equal(result?.sizeBytes, 8);
    } finally {
      // Remove only the per-thread dir — the shared scratch root may belong
      // to a live server.
      rmSync(threadDir, { recursive: true, force: true });
    }
  });

  it("allows PDFs inside the configured private scratch root without a cwd", async () => {
    const privateTempRoot = makeTempDir("saint-private-scratch-");
    const scratchRoot = path.join(privateTempRoot, "saint-codex-workspaces");
    const threadDir = path.join(scratchRoot, "private-thread");
    const pdfPath = path.join(threadDir, "private-scratch.pdf");
    mkdirSync(threadDir, { recursive: true });
    writeFileSync(pdfPath, Buffer.from("%PDF-1.4"));

    const result = await resolveAllowedLocalPreviewFile({
      requestedPath: pdfPath,
      cwd: null,
      scratchWorkspacesRoot: scratchRoot,
    });

    assert.equal(result?.path, realpathSync(pdfPath));
    assert.equal(result?.fileName, "private-scratch.pdf");
  });

  it("rejects PDFs outside the workspace even under the temp-dir image roots", async () => {
    // Temp/generated-image roots exist for agent-produced images in chat
    // markdown; documents must only ever be served from the workspace.
    const tempDir = makeTempDir("saint-pdf-outside-");
    const pdfPath = path.join(tempDir, "leak.pdf");
    writeFileSync(pdfPath, Buffer.from("%PDF-1.4"));

    const result = await resolveAllowedLocalPreviewFile({
      requestedPath: pdfPath,
      cwd: null,
    });

    assert.equal(result, null);
  });

  it("still allows images under the temp-dir roots without a workspace", async () => {
    const tempDir = makeTempDir("saint-image-tmp-root-");
    const imagePath = path.join(tempDir, "clip.png");
    writeFileSync(imagePath, Buffer.from([0x89, 0x50, 0x4e, 0x47]));

    const result = await resolveAllowedLocalPreviewFile({
      requestedPath: imagePath,
      cwd: null,
    });

    assert.equal(result?.path, realpathSync(imagePath));
  });

  it("allows videos inside a workspace and temp-dir roots", async () => {
    const workspace = makeTempDir("saint-video-workspace-");
    const workspaceVideo = path.join(workspace, "demo.mp4");
    writeFileSync(workspaceVideo, Buffer.from("00000018ftypmp42"));

    const inWorkspace = await resolveAllowedLocalPreviewFile({
      requestedPath: "demo.mp4",
      cwd: workspace,
    });
    assert.equal(inWorkspace?.path, realpathSync(workspaceVideo));
    assert.equal(inWorkspace?.fileName, "demo.mp4");

    const tmpVideo = path.join(workspace, "smoke-r1b.webm");
    writeFileSync(tmpVideo, Buffer.from("1a45dfa3"));
    const inTemp = await resolveAllowedLocalPreviewFile({
      requestedPath: tmpVideo,
      cwd: null,
    });
    assert.equal(inTemp?.path, realpathSync(tmpVideo));
    assert.equal(inTemp?.fileName, "smoke-r1b.webm");
  });

  it("allows images inside the Antigravity brain artifact directory and rejects non-images", async () => {
    const fakeRoot = path.join(
      process.cwd(),
      `.test-antigravity-brain-${process.pid}-${Date.now()}`,
    );
    const geminiConfigDir = path.join(fakeRoot, ".gemini");
    const brainDir = path.join(geminiConfigDir, "antigravity-cli", "brain", "conv-123");
    const imagePath = path.join(brainDir, "verify-mobile.png");
    const pdfPath = path.join(brainDir, "secret.pdf");
    mkdirSync(brainDir, { recursive: true });
    writeFileSync(imagePath, Buffer.from([0x89, 0x50, 0x4e, 0x47]));
    writeFileSync(pdfPath, Buffer.from("%PDF-1.4"));

    const previousGeminiConfigDir = process.env.GEMINI_CONFIG_DIR;
    process.env.GEMINI_CONFIG_DIR = geminiConfigDir;
    try {
      const allowedImage = await resolveAllowedLocalPreviewFile({
        requestedPath: imagePath,
        cwd: null,
        codexHomePaths: [],
      });
      assert.equal(allowedImage?.path, realpathSync(imagePath));

      if (process.platform === "win32") {
        const leadingSlashWinPath = `/${imagePath.replaceAll("\\", "/")}`;
        const allowedWithLeadingSlash = await resolveAllowedLocalPreviewFile({
          requestedPath: leadingSlashWinPath,
          cwd: null,
          codexHomePaths: [],
        });
        assert.equal(allowedWithLeadingSlash?.path, realpathSync(imagePath));
      }

      const rejectedPdf = await resolveAllowedLocalPreviewFile({
        requestedPath: pdfPath,
        cwd: null,
        codexHomePaths: [],
      });
      assert.equal(rejectedPdf, null);
    } finally {
      if (previousGeminiConfigDir === undefined) {
        delete process.env.GEMINI_CONFIG_DIR;
      } else {
        process.env.GEMINI_CONFIG_DIR = previousGeminiConfigDir;
      }
      rmSync(fakeRoot, { recursive: true, force: true });
    }
  });

  it("rejects Antigravity brain directories that symlink outside the Gemini config root", async () => {
    if (process.platform === "win32") return;
    const fakeRoot = path.join(
      process.cwd(),
      `.test-antigravity-brain-symlink-${process.pid}-${Date.now()}`,
    );
    const geminiConfigDir = path.join(fakeRoot, ".gemini");
    const cliDir = path.join(geminiConfigDir, "antigravity-cli");
    const outsideRoot = path.join(fakeRoot, "outside");
    const imagePath = path.join(outsideRoot, "conv-123", "shot.png");
    mkdirSync(cliDir, { recursive: true });
    mkdirSync(path.dirname(imagePath), { recursive: true });
    writeFileSync(imagePath, Buffer.from([0x89, 0x50, 0x4e, 0x47]));
    symlinkSync(outsideRoot, path.join(cliDir, "brain"), "dir");

    const previousGeminiConfigDir = process.env.GEMINI_CONFIG_DIR;
    process.env.GEMINI_CONFIG_DIR = geminiConfigDir;
    try {
      const result = await resolveAllowedLocalPreviewFile({
        requestedPath: imagePath,
        cwd: null,
        codexHomePaths: [],
      });
      assert.equal(result, null);
    } finally {
      if (previousGeminiConfigDir === undefined) {
        delete process.env.GEMINI_CONFIG_DIR;
      } else {
        process.env.GEMINI_CONFIG_DIR = previousGeminiConfigDir;
      }
      rmSync(fakeRoot, { recursive: true, force: true });
    }
  });

  it("rejects unsupported paths", async () => {
    const result = await resolveAllowedLocalPreviewFile({
      requestedPath: "/etc/hosts",
      cwd: null,
    });

    assert.equal(result, null);
  });
});
