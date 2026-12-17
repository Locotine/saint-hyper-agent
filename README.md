<div align="center">
  <img src="./apps/desktop-rust/icons/256x256.png" alt="Saint Hyper Agent" width="112" height="112" />
  <h1>Saint Hyper Agent</h1>
  <p><strong>A focused, local-first workspace for coding agents.</strong><br>
  Projects, multi-provider sessions, native Rust fast tools, Code Mode WASM sandbox, Flows, Kanban, Tasks, Automations, Cyber Security, Remote SSH hosts, and Mobile PWA sync — in one desktop app.</p>

  <p>
    <a href="https://github.com/Locotine/saint-hyper-agent/releases/latest">
      <img src="https://img.shields.io/github/v/release/Locotine/saint-hyper-agent?style=flat-square&color=2563eb&label=Release" alt="Latest Release" />
    </a>
    <a href="./LICENSE">
      <img src="https://img.shields.io/badge/License-GPL--3.0-16a34a?style=flat-square" alt="GPL-3.0 License" />
    </a>
    <img src="https://img.shields.io/badge/Desktop-Tauri%20v2%20%C2%B7%20Rust-f97316?style=flat-square" alt="Tauri v2 Rust" />
    <img src="https://img.shields.io/badge/Platforms-Linux%20%C2%B7%20macOS%20%C2%B7%20Windows-64748b?style=flat-square" alt="Platforms" />
  </p>

  <p>
    <a href="https://github.com/Locotine/saint-hyper-agent/releases/latest">⬇️ Download v1.5.12</a>
    &nbsp;·&nbsp;
    <a href="./docs/README.md">📚 Documentation</a>
    &nbsp;·&nbsp;
    <a href="./REMOTE.md">🌐 Remote SSH</a>
    &nbsp;·&nbsp;
    <a href="./docs/external-mcp.md">🔌 MCP Integration</a>
    &nbsp;·&nbsp;
    <a href="./CHANGELOG.md">📝 Changelog</a>
    &nbsp;·&nbsp;
    <a href="https://github.com/Locotine/saint-hyper-agent/issues">🐛 Report an Issue</a>
  </p>
</div>

<br />

<div align="center">
  <img src="./docs/assets/01-workspace-chat.png" alt="Saint Hyper Agent — Main Workspace & Multi-Provider Composer" width="100%" />
  <br />
  <sub><em>Main Workspace — Projects, Remote Hosts, live usage rings, and multi-provider composer</em></sub>
</div>

<br />

> [!NOTE]
> Saint Hyper Agent is under active development. The current release is **v1.5.12** — see [CHANGELOG.md](./CHANGELOG.md) for the complete version history.

## 🧭 Workspace Architecture

| Layer                   | Responsibility                                                                                   |
| :---------------------- | :----------------------------------------------------------------------------------------------- |
| 📁 **Project**          | Repository context, settings, worktrees, and related work.                                       |
| 💬 **Thread**           | Task-specific conversation, live context monitor, nested subagents, state, and history.          |
| 🤖 **Provider Session** | Authenticated local or remote coding-agent runtime executing the task.                           |
| 🧰 **Workspace Tools**  | Native Rust Fast Harness, Code Mode sandbox, Diff, Terminal, Browser, Editor, Previews, and Git. |

---

## ✨ Capabilities

### 1. ⚡ Saint Fast Harness & Auto Reasoning Effort

Sub-millisecond, zero-AI in-place workspace tools compiled directly into the Rust desktop host (`fast_tools_host`, with bit-for-bit TypeScript fallback):

- **Repo & Code Navigation**: `saint_repo_map` (PageRank-ranked symbol map), `saint_code_read` (hashline-anchored line/outline/symbol reader with ETag delta re-reads), and `saint_code_search` (ripgrep-style workspace search).
- **Atomic In-Place Editing**: `saint_patch_lines`, `saint_patch_symbol`, `saint_write_file`, `saint_replace_in_files`, `saint_patch_json` (comment-preserving JSONC & TOML), `saint_batch` (parallel reads + serialized writes), and `saint_run_check` (condensed Vitest/Cargo/TypeScript/Biome/Oxlint logs).
- **Automatic `Auto` Effort Routing**: selectable `Auto` reasoning effort (`Shift+Tab`) across Codex, Claude, and Antigravity — routes trivial prompts to fast/low effort and escalates complex architectural tasks automatically.

### 2. 🧪 Saint Code Mode & MCP Connectors

Compile permitted `AgentGateway` tools and connected 3rd-party MCP Connectors / `McpHub` stdio servers into compact TypeScript `.d.ts` namespaces (`api.saint.*`, `api.connectors.*`):

- Search APIs via `saint_api_search` and execute multi-step workflows in a single turn via `saint_api_execute` (with an inline API index for zero-round-trip turn-1 execution).
- Runs inside an isolated **QuickJS-NG WASM sandbox** (0 network/fs access, 32 MiB memory cap, 2s CPU slice interrupt, 50-RPC ceiling, concurrent `Promise.all` waves, lossless `Ledger` spillover, and mutation approval gates).

### 3. 🔀 Flows — Multi-Agent Pipelines with Gates

Chain multiple agents (`Architect → Coder → QA → Security → Reviewer`, Bugfix, Refactor safely, Triage, Security sweep) where each step is verified by a gate command before the next begins:

![Saint Hyper Agent — Flows](./docs/assets/02-flows.png)

### 4. 📋 Kanban Board & ✅ Tasks

Track drafted prompts, running agent turns, approvals, and completed chats on the **Kanban** board, or capture to-dos in **Tasks** and hand them directly to an agent when ready:

![Saint Hyper Agent — Kanban Board](./docs/assets/03-kanban.png)

![Saint Hyper Agent — Tasks](./docs/assets/04-tasks.png)

### 5. ⏰ Automations

Schedule recurring agent runs with policies, memory, and outcomes attached directly to projects and threads:

![Saint Hyper Agent — Automations](./docs/assets/05-automations.png)

### 6. 🛡️ Cyber Security Assessment

Run self-contained security assessments on local projects before shipping to production, with selective audit areas and scanner coverage:

![Saint Hyper Agent — Cyber Security](./docs/assets/06-cyber-security.png)

### 7. 🔍 Integrated Workspace Tools, Diff & Context Monitor

Inspect stacked or side-by-side diffs, live Context Monitor, Git actions, local dev servers, native Rust PTY terminals, integrated browser with WebMCP support, and file editor right alongside the active thread:

![Saint Hyper Agent — Integrated Workspace Tools, Context Monitor & Diff](./docs/assets/07-workspace-tools.png)

| Surface               | Purpose                                                                                                      |
| :-------------------- | :----------------------------------------------------------------------------------------------------------- |
| 🔍 **Changes & PRs**  | Inspect stacked or side-by-side diffs, changed files, GitHub PRs, and review state.                          |
| 💻 **Terminal**       | Native Rust PTY terminals in the local or remote project environment.                                        |
| 🌍 **Browser**        | Integrated browser next to the thread with WebMCP tool support and inline PWA `<iframe>` HTML previews.      |
| 📝 **Files / Editor** | Browse, inspect, and edit project files in context with sandboxed HTML, image, Mermaid, and video previews.  |
| 🌿 **Git**            | Branches, commits, pushes, managed worktrees, and in-memory `gitlab-login` for self-hosted GitLab instances. |

### 8. 🤖 Provider-Native Integrations & Handoffs

Saint connects to coding-agent runtimes installed and authenticated locally (or on Remote SSH hosts), with live Context Monitor and nested subagent trees:

| Runtime         | Local Integration                           |
| :-------------- | :------------------------------------------ |
| **Codex**       | Codex CLI / app-server                      |
| **Claude**      | Claude Code                                 |
| **Cursor**      | Cursor agent runtime                        |
| **Antigravity** | Antigravity CLI (`agy`) over ACP            |
| **Grok**        | Grok Build                                  |
| **Droid**       | Factory Droid                               |
| **OpenCode**    | OpenCode and its configured model providers |
| **Pi**          | Pi and its configured model providers       |
| **Oh My Pi**    | Oh My Pi (`omp`) CLI                        |
| **Devin**       | Devin CLI                                   |

### 9. 🌐 Remote SSH Hosts, Mobile LAN / Tailscale Relay & PWA

Open projects on another Linux/macOS/Windows machine directly inside Saint Hyper Agent — with split views, SSH-forwarded dev servers, and zero `npm` / compiler requirements on the remote host (only Node.js 22.16+ / 23.11+ / 24+, `tar`, and optional `tmux`):

- **Per-Client SSH Isolation & Passphrase Dialog**: connect via `~/.ssh/config` aliases with an interactive `SSH_ASKPASS` passphrase prompt (with optional per-host Remember), while keeping multiple desktop clients isolated in separate tmux/server instances on shared remote accounts.
- **In-Memory `gitlab-login` & Live CLI Shim**: authenticate to self-hosted GitLab instances per host purely in RAM (never written to disk) with automatic token revocation and live `git` / `gitlab-login` shimming across running terminals and agent sessions.
- **Persistent QR / Tailscale Pairing & N-Device Live Sync**: pair phones, tablets, or browsers once via **Settings → Remote hosts → Mobile & LAN access** (with optional **1-click Tailscale HTTPS**), syncing chats, folders, nested sessions, unread dots, themes, and drafts in real time.
- **Installable Mobile PWA**: add Saint to your phone or tablet home screen with Multi-Host Connection Hub, mobile Right Sidebar, safe-area support for iPhone Dynamic Island/notch, and **Termius-style responsive pinch-to-zoom**.

See [REMOTE.md](./REMOTE.md) for requirements, remote layout, and security boundaries.

### 10. ⚙️ Settings, External MCP & Preferences

Configure default providers, models, reasoning effort, managed worktrees, MCP connections, connectors, appearance, and workspace preferences in one place:

![Saint Hyper Agent — Settings](./docs/assets/08-settings.png)

See [docs/external-mcp.md](./docs/external-mcp.md) for scoped External MCP setup and permission boundaries.

---

## 📦 Installation

### Desktop Application

The latest release is **v1.5.12** (see [CHANGELOG.md](./CHANGELOG.md)). Download from [GitHub Releases](https://github.com/Locotine/saint-hyper-agent/releases) or build from source. Installed apps auto-update from the same feed.

| Platform                      | Artifact                                     | Install                                                                                           |
| :---------------------------- | :------------------------------------------- | :------------------------------------------------------------------------------------------------ |
| 🐧 **Linux x86_64**           | `Saint-Hyper-Agent_<version>_amd64.AppImage` | Make executable (`chmod +x`) and run.                                                             |
| 🐧 **Ubuntu / Debian x86_64** | `Saint-Hyper-Agent_<version>_amd64.deb`      | `sudo apt install ./Saint-Hyper-Agent_<version>_amd64.deb` (Ubuntu 22.04+/24.04+, Debian 12/13+). |
| 🪟 **Windows x64**            | `Saint-Hyper-Agent_<version>_x64-setup.exe`  | Run the NSIS installer (unsigned builds may show SmartScreen).                                    |
| 🍎 **macOS (Apple Silicon)**  | `Saint-Hyper-Agent_<version>_aarch64.dmg`    | Open the DMG and drag **Saint Hyper Agent** to Applications (macOS 13+).                          |
| 🍎 **macOS (Intel)**          | `Saint-Hyper-Agent_<version>_x64.dmg`        | Same as Apple Silicon.                                                                            |

<details>
<summary><strong>📌 Platform & Upgrade Notes</strong></summary>

- **Debian package rename**: From `v1.2.10` onward, the Debian package is named `saint-hyper-agent` (replacing earlier `saint` 1.x packages that conflicted with Debian's unrelated `saint` package).
- **Tauri v2 / Rust shell**: Built with Tauri v2 (`apps/desktop-rust`). Electron installs (`<= 1.1.17`) do not auto-update to Tauri; quit Electron and install the Tauri build from GitHub Releases. Threads, projects, and server settings in `~/.saint` carry over.
- **macOS Gatekeeper**: Builds are not notarized yet. If macOS blocks launch, open **System Settings → Privacy & Security → Open Anyway**, or run:
  ```bash
  xattr -dr com.apple.quarantine "/Applications/Saint Hyper Agent.app"
  ```
- **Git requirement**: Workspace Git features require [Git 2.29+](https://github.com/git/git/blob/v2.29.0/Documentation/RelNotes/2.29.0.txt).
- **Unified Stable channel**: All previously Beta features (Remote SSH, native editor, MCP connectors, Groups, Tasks, and audio trail) ship in Stable; Saint Beta is retired.

</details>

### 🔑 Provider Setup

Saint uses the provider installations and subscriptions already configured on your machine. Install and authenticate the runtime you want to use before starting a session (for Codex, see [Codex CLI setup](https://github.com/openai/codex)).

### 🛠️ Run from Source

Requires [Bun 1.4.4](https://bun.sh/) and [Node.js 24.13.1](https://nodejs.org/).

```bash
git clone https://github.com/Locotine/saint-hyper-agent.git
cd saint-hyper-agent
bun install
bun run dev
```

<details>
<summary><strong>🧪 Typecheck & Build Installers</strong></summary>

**Typecheck** (TypeScript 7 + native Effect checker across all workspaces):

```bash
bun run typecheck
```

**Build native Tauri desktop installers** (run on each target OS):

```bash
bun install --frozen-lockfile
cd apps/desktop-rust
bun run build:sidecar
bunx @tauri-apps/cli@^2.4.0 build
```

Releases are published automatically by [`.github/workflows/release-tauri.yml`](./.github/workflows/release-tauri.yml) when a `vX.Y.Z` tag is pushed.

</details>

---

## 🤝 Contributing

Bug fixes, reliability improvements, performance work, documentation, and maintenance changes are welcome.

Read [CONTRIBUTING.md](./CONTRIBUTING.md) before opening a pull request. For a reproducible issue, [open an issue](https://github.com/Locotine/saint-hyper-agent/issues) with your Saint version, OS, runtime, and relevant logs.

## 👤 Maintainer

Maintained by **Locotine** at [github.com/Locotine/saint-hyper-agent](https://github.com/Locotine/saint-hyper-agent). Third-party notices are kept in [NOTICE](./NOTICE).

## 📄 License

Saint Hyper Agent is licensed under the [GNU General Public License v3.0 (GPL-3.0)](./LICENSE). It includes software originally released under the MIT License; that notice is preserved in [NOTICE](./NOTICE).
