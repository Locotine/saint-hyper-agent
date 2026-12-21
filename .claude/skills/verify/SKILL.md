---
name: verify
description: Verify Saint CI/release parity (including Fast Harness & Rust bridge) and run an isolated Saint instance for real-provider runtime verification.
---

# Verify: CI/Release Parity & Local Runtime Verification

Two-part verification flow for Saint + Fast Harness:

1. **Pre-push CI & Tauri release gate** — ensures a green `/verify` prevents failures in `.github/workflows/ci.yml` and `.github/workflows/release-tauri.yml`.
2. **Isolated runtime verification** — launches an isolated Saint server + web (+ optional live Rust `fast_tools_bridge`) without touching `~/.saint` or default dev ports.

## 1. Pre-Push CI & Fast Harness Parity Gate

Run the unified Fast Harness verification gate before committing or pushing:

```bash
# Standard pre-push gate (Ubuntu-LF oxfmt, brand/windows-runtime/migrations/lint/typecheck,
# Cargo.lock + check:rust + test:rust, Rust server workspace tests + clippy -D warnings,
# and Chromium effort/composer CI browser tests):
bun run verify:fast-harness

# Full pre-push + release-readiness gate (adds web/rust-server/preloadBridge/remote-install builds,
# and Windows process shared tests on Windows):
bun run verify:fast-harness -- --full

# Complete release gate (static + Rust clippy/tests + desktop-rust + TS tests + web/server/remote-install builds):
bun run verify:release

# Fast inner-loop without Chromium browser tests:
bun run verify:fast-harness -- --skip-browser

# Optional: also compile the standalone saint-server sidecar binary:
bun run verify:fast-harness -- --full --sidecar
```

### Hard gates: no stubs, no contract drift

`verify:fast-harness` (and `verify:release`) fail on either of these. Do not skip or weaken them to get green:

| Gate                         | Command                        | Fails when                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| ---------------------------- | ------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Rust stub guard              | `bun run check:rust-stubs`     | A production `crates/*/src` handler answers with a constant empty success (`{ ok: true }`, `{ items: [] }`, `{ available: false }`), a wildcard arm turns unknown methods into success, or `todo!()`/`unimplemented!()` ships. Fix it with real behavior or `METHOD_NOT_FOUND`/a domain error. Stubs that predate the guard sit in `scripts/rust-stub-guard.baseline.json`; that list only shrinks (a fixed entry must be deleted; never add one). |
| Rust ↔ contracts conformance | `bun run check:rust-contracts` | A live, isolated `saint-server` (temp home, free port) returns a result or stream chunk that the `@saint/contracts` schema rejects for any read-only RPC, or a scripted case (keybindings, thread detail/transcript, seeded project/thread) breaks. `METHOD_NOT_FOUND` is reported, not failed. Pass `--skip-build` to reuse `target/debug/saint-server`, `--json` for machine output.                                                             |

### What `.github/workflows/ci.yml` + `release-tauri.yml` check (and why `verify:fast-harness` catches it)

| CI / Release Lane                                                                                   | Covered by `verify:fast-harness`                                                                | Notes                                                                                                                                                                                                   |
| --------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `static-fast` (`fmt:check`, `brand:check`, `windows-runtime:check`, `lint`)                         | Yes (always)                                                                                    | Normalizes changed files `CRLF -> LF` in a temp dir before running `oxfmt --check`, matching Ubuntu CI even on Windows checkouts.                                                                       |
| `static-typecheck` (`bun run typecheck`)                                                            | Yes (always)                                                                                    | Native `tsgo` across all 5 TS workspace packages (legacy `apps/server` was removed and replaced by `crates/saint-server`).                                                                              |
| `migration_lineage` (`bun run migrations:check`)                                                    | Yes (always)                                                                                    | Checks canonical schema lineage against released migration tags.                                                                                                                                        |
| `rust-server-ci.yml` (`cargo test --workspace`, `cargo clippy --all-targets -- -D warnings`)        | Yes (always)                                                                                    | Validates the standalone native Rust backend (`crates/saint-*`), including SQLite, PTY (`portable-pty`), git, providers, and RPC handlers. Followed by the stub guard and contract conformance gates.   |
| `unit` (`@saint/contracts`, `@saint/shared`, `@saint/web`, `@saint/desktop-rust`, `@saint/scripts`) | Core suites + `--full` windows_process                                                          | For broad refactors, also run `bun run test` (or `bun run verify:release`).                                                                                                                             |
| `browser` (`components` + `chat-workflows`)                                                         | Effort & composer suites (`TraitsPicker`, `ComposerModelPicker`, `ChatView` `Shift+Tab`/effort) | Always pass `--project=<name>` to `test:browser:ci` to avoid port `51100` collision across browser projects on Windows.                                                                                 |
| `build` (`apps/web build`, `bun run build:server`, `apps/desktop-rust build:bridge`)                | Yes (`--full`)                                                                                  | Verifies native Rust `saint-server` binary and `apps/desktop-rust/dist-bridge/preloadBridge.iife.js` exporting `desktopBridge`.                                                                         |
| `windows_process` (`packages/shared` Windows process tests)                                         | Yes (`--full` on Windows)                                                                       | `node-pty` was replaced by native Rust `portable-pty` inside `crates/saint-terminal`.                                                                                                                   |
| `release-tauri.yml` `preflight` (`Cargo.lock`, `apps/desktop-rust test`, `test:rust:desktop`)       | Yes (always)                                                                                    | Runs `cargo metadata --locked`, `check:rust`, and `desktop-rust` lib tests so Rust regressions never wait until release tagging.                                                                        |
| `release-tauri.yml` `build_remote_servers` + `build_tauri` (`build:remote-install`)                 | `--full` / `--sidecar`                                                                          | Builds multi-arch POSIX `saint-server` bundles (`linux-x64`, `linux-arm64`, `darwin-arm64`, `darwin-x64`) into `bundle-<os>-<arch>.tar.gz` with GitHub Release download fallback + SHA256 verification. |

## 2. Isolated Runtime Launch (with optional live Rust Fast Tools bridge)

How to launch an isolated Saint instance (server + web) to observe UI and Fast Harness behavior, without touching `~/.saint` or the default dev ports.

```bash
# 0. (Optional, recommended for Fast Harness runtime parity with packaged desktop)
# Build and start the standalone Rust fast_tools_host loopback bridge:
cargo build --manifest-path apps/desktop-rust/Cargo.toml --release --example fast_tools_bridge
# Running `apps/desktop-rust/target/release/examples/fast_tools_bridge(.exe)` prints one JSON line:
#   {"port": <PORT>, "token": "<TOKEN>"}
# Keep its stdin open while the isolated server runs, and pass SAINT_RUST_TOOLS_PORT / SAINT_RUST_TOOLS_TOKEN below.

# 1. Server (native Rust `saint-server`, from the directory you want as the workspace/project cwd):
SAINT_HOME=<scratch>/saint-home \
SAINT_PORT=3899 SAINT_MODE=web SAINT_NO_BROWSER=1 \
SAINT_RUST_TOOLS_PORT=<BRIDGE_PORT> SAINT_RUST_TOOLS_TOKEN=<BRIDGE_TOKEN> \
VITE_DEV_SERVER_URL=http://localhost:5899 \
cargo run --manifest-path <repo>/Cargo.toml -p saint-server &

# 2. Web (vite dev):
cd <repo>/apps/web && PORT=5899 VITE_WS_URL=ws://localhost:3899 bun run dev &
```

Then open http://localhost:5899/.

This launches only `crates/saint-server` (native Rust) and `apps/web` (plus the optional `fast_tools_bridge` loopback host). Legacy `apps/server` (TypeScript/Bun) and `apps/desktop` (Electron) have been removed.

### Fast Harness Runtime Verification Checklist (Real Provider Sessions)

When verifying Fast Harness changes in the isolated instance:

- **Rust bridge active vs fallback**: Confirm `saint_repo_map`, `saint_code_read`, `saint_code_search`, `saint_write_file`, `saint_patch_lines`, `saint_replace_in_files`, `saint_patch_symbol`, `saint_patch_json`, `saint_batch`, and `saint_run_check` succeed with `SAINT_RUST_TOOLS_PORT`/`TOKEN` set, and also degrade transparently to the TS fallback engine when the bridge env vars are unset.
- **Auto effort routing**: Verify `Auto` appears and persists in the composer effort picker for Codex, Claude, and Antigravity models (including `Shift+Tab` cycling), and confirm trivial prompts route to low/minimal effort while complex architectural prompts escalate cleanly.
- **Tool telemetry**: Inspect the isolated `<SAINT_HOME>` SQLite/thread activity (`saint_read_thread_activity`) to verify Fast Tools are dispatched directly rather than shell writes (`cat >`, `Set-Content`, `node -e`) and that `saint_run_check` returns condensed failure logs.

## Cleanup

Stop all launched processes (`apps/web`, `apps/server`, and `fast_tools_bridge` if started), then check `git status`. The vite dev server's TanStack Router plugin can regenerate `apps/web/src/routeTree.gen.ts` with a different route order on Windows; restore it with `git checkout -- apps/web/src/routeTree.gen.ts` unless the change under test adds or removes routes. Never commit verification artifacts (`benchmarks/fast-harness/results/*.json` unless deliberately updating baseline measurements; pass `--no-write` when running `benchmarks/fast-harness/run-tasks.ts` during checks).

## Gotchas

- **Windows `oxfmt --check` CRLF noise**: On Windows checkouts with `core.autocrlf=true`, raw `bun run fmt:check` reports CRLF diffs on untouched files, masking real formatting bugs that fail Ubuntu CI's `static-fast`. Always use `bun run verify:fast-harness` (which runs LF-normalized `oxfmt --check` on changed files) before pushing.
- **Browser CI port `51100` collision**: Running `bun run --cwd apps/web test:browser:ci` without `--project=<name>` launches multiple browser projects concurrently against port `51100` on Windows. Always pass `--project=components`, `--project=chat-workflows`, `--project=chat-projects`, or `--project=chat-follow` (matching `ci.yml`).
- **`ci-contracts.test.mjs` on Windows**: `.github/scripts/ci-contracts.test.mjs` parses `.github/workflows/ci.yml` with `\n` line endings and runs `bash`; it runs authoritatively on Ubuntu CI (`static-fast`). Keep `.github/workflows/ci.yml` LF-formatted if you edit it.

- Preflight the ports before launching: run `lsof -nP -iTCP:<port> -sTCP:LISTEN` (Windows: `netstat -ano | rg ":<port> "`) on both the server and web ports (check IPv4 and IPv6 listeners — a `:::port` entry collides even when `127.0.0.1` looks free). If you use `scripts/dev-runner.ts dev`, read its dry-run output for the real port map first.
- `SAINT_AUTH_TOKEN` is inherited from the launching shell: a server started with it set requires auth the web client does not have, which produces a healthy-but-disconnected UI. Unset it in the isolated test process only — never strip it from production policy.
- `VITE_DEV_SERVER_URL` on the **server** is required — without it the WS handshake from the vite origin is rejected with 403 (see `apps/server/src/trustedOrigins.ts`).
- `VITE_WS_URL` on the **web** side tells the app where the WS server lives (`apps/web/src/wsTransport.ts`).
- Default ports are 3773 (server) / 5733 (web), with no automatic per-checkout offset. The dev runner uses an explicit `SAINT_PORT_OFFSET` or derives an offset from `SAINT_DEV_INSTANCE` when supplied — pick explicit distinct ports and confirm the dry-run output to avoid colliding with a running dev instance.
- Add a disposable git workspace through the sidebar's **Projects → Add project**
  button and enter its absolute folder path. If New project in the composer
  picker does not open the dialog, use this sidebar entry point instead.
- To see diffs: select a git workspace with uncommitted changes, then click the **+N −N** toggle in the top-right chat header — it opens the DiffPanel (working-tree diff). No project/thread needed.
- Server tests: don't run the suite from a checkout under `/private/tmp` — `localImageRoute.test.ts` fails there (its "outside the workspace" fixture lands in an allowed temp root). It passes from a normal checkout and on CI.

## Playwright driving

Chrome extension may be unavailable; `playwright` is a devDependency of `apps/web` — import it by absolute path from `apps/web/node_modules/playwright/index.mjs` in a scratch script.

## Real provider feature verification

The Mind- and Kanban-specific bullets below describe the feature branches
under test (`agent/mind-feature-rebased`, `agent/kanban-v2-clean`), not
mainline UI — run them while checking out or merging those branches.

- Use an installed, authorized provider/model, selected explicitly in the UI.
  Wait for model discovery to resolve before sending; a new composer can briefly
  display loading placeholders or default to a different model than expected.
- A real UI-initiated turn exercises the browser WebSocket transport and provider
  gateway. Keep mechanical tool coverage separate from behavioral feature tests.
- For continual-learning memory, naturally teach a project preference without
  naming tools. Check its appearance in Mind, then ask a relevant question in a
  **new thread in the same project**. Expand the worked/tool rows to distinguish
  retrieval from conversation recollection or a plausible generic answer.
- If a natural targeted query misses a saved fact, retain that failure before
  trying a broad question about remembered facts. A successful broad recall does
  not retroactively prove spontaneous recall on the original task.
- To verify Mind auto-refresh, mount Mind before the agent saves, then leave it
  untouched for at least one polling interval. Navigating, refreshing, or editing
  a memory during the observation window is not independent polling evidence.
- Project chips require multiple memory-bearing projects. Use distinct facts in
  two disposable projects and verify each filter and each project profile.
- Kanban's overview and per-project board are separate views. Click the project
  heading for the four-column Attention board. For keyboard draft reorder, focus
  the inner card button before Alt+ArrowUp/Down.
- An idle-draft move-to-Done refusal requires a draft **without a goal**. Setting
  a goal can start provider work and invalidate that precondition. Read the card
  immediately before the probe, and retain the exact runtime error.
- Do not manufacture aged/stale or high-volume cap evidence by mutating a live
  database. Use authorized fixtures or report those coverage gaps explicitly.

## Hubs-web testing (hub panel, hub threads, library)

- There is no UI path to open a chat inside an unconfigured hub (the hub row
  only expands; "New thread" on the threads surface opens Create project). To get
  a hub thread, register a client-side draft in DevTools console:
  `(await import('/src/composerDraftStore.ts')).useComposerDraftStore.getState()
.registerDraftThread('<uuid>', {projectId:'<realProjectId>', entryPoint:'chat',
createdAt:new Date().toISOString(), envMode:'local'})`.
  Read the real projectId from `useStore.getState().projects` — do not type it
  from notes; a mistyped id resolves to no project, `isGroupContainer` stays
  false, and the Hub/Library header toggles silently disappear. Repoint a wrong
  id with `setDraftThreadContext(threadId, {projectId})`.
- For navigation that must keep drafts alive, use
  `(await import('/src/appNavigation.ts')).appHistory.push('/<threadId>')`.
  Typing a URL in the address bar is a full reload: drafts are lost and any id
  not in `useStore.threads`/`draftThreadsByThreadId` bounces to a fresh chat via
  createFreshChat. Coordinator/agent threads are not in `threads`, so their
  URLs are not deep-linkable after reload — use in-session nav or a draft.
- Store/logic probes (DevTools console via cmd+alt+j — `read_dom`/
  `browser_console` tools report "Chrome is not in the foreground"):
  `useStore.getState()` from `/src/store.ts` (threads, projects,
  sidebarThreadSummaryById, threadsHydrated); `/src/workspacePathsStore.ts`
  (groupsWorkspaceRoot); `/src/lib/groupProjects.ts` (isGroupContainerProject);
  `/src/storeSelectors.ts` (createProjectSelector). Settings live in
  `localStorage['saint:app-settings:v1']` (e.g. showGroupsSection).
- Library panel refresh: the library root is
  `<SAINT_HOME>/dev/project-context/<projectId>/library`; `library.list` uses
  fs.readdir, so files/dirs created on disk appear without UI actions. Refresh
  is triggered by the window `focus` event — do a real OS-level blur/focus
  (`open -a TextEdit`, then re-activate the specific Chrome window via the
  Window menu; `open -a "Google Chrome"` may surface a different Chrome window).
- Coordinate mapping on the test Mac: real display 1600x1200, tool screenshot
  space 1024x768 (≈0.64 scale, +~88px browser chrome y). With DevTools docked,
  innerWidth≈1045 and the page is the left ~669px of the screenshot — get DOM
  positions via `getBoundingClientRect()` in console, click `(x*0.64,
(88+y)*0.64)`. In-app toasts can cover the header panel toggles.
- GroupSettingsDialog saves without provider credentials (falls back to
  codex/gpt-5-codex) and creates the coordinator thread server-side; the
  coordinator's first turn then errors "Codex CLI is not installed" — expected
  in a no-credential env, not a config failure.

## Devin Secrets Needed

None for an already available no-auth provider/model in an isolated instance.
Otherwise obtain the chosen provider's required credential through the approved
secret mechanism; never put secret values in this skill or test artifacts.
