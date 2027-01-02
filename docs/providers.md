# Providers

Saint does not host models or sell a separate model subscription. It operates supported
coding-agent runtimes installed and authenticated on your machine, then presents them through one
consistent workspace.

## Background compaction

Turn on **Settings → General → Background compaction** to reduce the pause when a long chat fills
its context window. It is off by default because preparing a summary costs tokens even if you never
use it. Existing chats pick up changes when they can resume safely, after tasks and approvals
finish.

- **Codex 0.169.0+** handles timing and summaries itself. Saint passes
  `features.async_compaction=true` unless the account or active profile already sets it. This
  leaves `config.toml` unchanged.
- **Claude Code** runs `/compact` on a copy between turns, using the same account and model with
  tools, hooks, and MCP servers disabled. Auto-compact must be on. If you send a message before
  the summary is ready, the chat continues on the original session. Saint also skips the copy if
  either transcript changes.

Claude uses the CLI's auto-compact threshold, which can be lower than the model's context window.
Saint excludes the previous summary when measuring the available space. It starts at 95% full, or
as early as 65% if another turn like the last one would hit the threshold. A long sequence of tool
calls can still fill the window within a single turn and pause for native compaction.

## Compact when idle

Turn on **Settings → General → Compact when idle** to summarize a large chat while you are away, so
your next message neither waits for a summary nor sends the whole history again. It is off by
default because a summary costs tokens and drops detail from the model's view.

Saint compacts a chat once, 15 to 60 minutes after its last turn, when the context is at least half
full or holds 200,000 tokens. It skips archived and settled chats, subagents, and chats that wait
for an approval, an answer, or a plan decision. If you send a message meanwhile, Claude Code, Codex,
and Antigravity stop and your message goes ahead; with OpenCode it waits for the summary.

| Provider    | How it compacts                           |
| ----------- | ----------------------------------------- |
| Claude Code | `/compact` in the chat's own session      |
| Codex       | The app server's native thread compaction |
| OpenCode    | The server's native session summary       |
| Antigravity | `/compact` in the chat's own conversation |

## Prompt suggestions

After a turn finishes, the empty composer shows what you might write next. Press **Tab** to insert
it; nothing is sent until you send it. The request goes to the chat's own provider and account, on
the machine where the chat runs, and costs a few tokens per turn (about 30,000 input tokens with
Antigravity, whose CLI always sends its own instructions).

Suggestions use the provider's cheapest model with Auto effort, whatever model the chat or the
text generation setting uses:

| Provider    | Model                                                                               |
| ----------- | ----------------------------------------------------------------------------------- |
| Claude      | Haiku                                                                               |
| Codex       | GPT-6 Luna                                                                          |
| Antigravity | Gemini Helium                                                                       |
| OpenCode    | The lowest listed price of the same upstream provider; the chat's model if unpriced |

If that model fails quickly, for example because a plan or gateway does not have it, Saint asks the
chat's own model instead. Saint asks once per turn, only for turns
that finished in the last five minutes, not on touch-only devices, and not in a Learn lesson, where
it would give the answer away. Turn it off in
**Settings → General → Prompt suggestions**.

## Settings on connected hosts

Background compaction, Compact when idle and Check Claude usage apply on the machine that holds the
chat. Saint sends these settings to each connected host when it connects and when you change them. The host needs a Saint
version that knows the setting.

Provider accounts, tools and switches belong to the machine that runs the agent. Choose a host at the
top of **Settings → Providers** to see and change what its own Saint uses, add a second account there,
or sign in again. Nothing is copied from this computer. These settings apply to the whole host: other
desktops that reach the same account on it share them.

## Supported providers

| Provider    | What Saint connects to                                       |
| ----------- | ------------------------------------------------------------ |
| Claude Code | Your installed Claude Code runtime and authenticated account |
| Codex       | Your installed and authenticated Codex CLI                   |
| OpenCode    | Your local OpenCode runtime and configured model providers   |
| Antigravity | Your installed and authenticated Antigravity CLI             |

Saint supports these four providers only. Older data that names a provider Saint no longer supports
(Cursor, Devin, Droid, Grok, Oh My Pi, or Pi) stays readable: its threads continue on Codex with
Codex's default model, and its settings and accounts are ignored. An agent that asks the Saint
gateway for one of them gets an error that lists the supported providers.

Provider availability can differ between the current stable release and development builds. Use the
provider settings in your installed Saint version as the authoritative list for that build.

## Claude sign-in and usage

Saint runs your own Claude Code with the login it keeps. It never sends a Claude token anywhere,
never renews one, and does not pretend to be Claude Code. It only checks on this computer whether a
saved login exists and is still valid.

To show how much of your plan limits is left, Saint starts a short Claude Code session that sends no
prompt and asks it. Each account is asked at most every 15 minutes, one after another; **Refresh**
asks sooner, but not twice within a minute. If Claude Code cannot answer, the last values stay
visible for up to an hour with a note. Claude Code marks this answer as experimental, so an update
of it can make usage unavailable until Saint follows.

Turn it off in **Settings → Usage → Check Claude usage**. Hubs that wait for quota then do not wait
for Claude.

## Antigravity usage and voice input

Antigravity quota comes from `agy usage` (version 1.5.22 or newer), and only when you press
**Refresh** in **Settings → Usage**: Google does not support apps that poll the quota of personal
plans. Saint never reads the Antigravity token. The answer stays shown with its age for up to five
hours or until Saint closes, and a window that has started anew is left out. A hub that waits for
quota knows only this last answer. Signing in with a Gemini API key gives no quota.

Voice input sends the recording to ChatGPT with the sign-in of your Codex CLI, and Saint names itself
in that request.

## What Saint manages

Saint provides the shared operating surface around each provider:

- Project and task ownership
- Provider and model selection
- Conversation and tool activity
- Approvals and user-input requests
- Terminal, browser, file, and diff surfaces
- Git environments and checkpoints
- Session continuation where supported
- Provider handoffs
- Usage information where the provider exposes it

Commands remain ordered within a task, while independent tasks use separate delivery lanes
with bounded concurrency. A command receipt confirms durable acceptance; provider execution
continues in the background. After restart, Saint resumes from the settled event prefix and
the delivery journal, preserving completed deliveries and requiring reconciliation for ambiguous
provider calls. A task waiting on a slow provider operation does not hold another task's lane.
Recovery also isolates persisted child commands whose owning task is missing or deleted. It
does not create a replacement provider session or resend those commands. Undispatched work is
blocked, ambiguous delivery results keep their uncertainty, and a surviving child is marked
with an error while unrelated tasks remain usable. Persisted Claude compaction reviews with an
unavailable owner remain held for reconciliation; startup skips their provider recovery instead
of failing or resending the held message.

An uncertain delivery remains blocked after a server restart. **Unblock thread** reconciles
that delivery; it does not stop a provider process that is still running. For a stalled Claude
turn, use **Stop** first and wait for session retirement, then abandon the uncertain delivery
with **Unblock thread** before explicitly sending a new message. An ambiguous Claude send
on a root thread stays blocked while this server owns a live or unverified runtime. Stop's dispatch acknowledgement
alone does not prove that cleanup finished. A missing native interrupt acknowledgement is not
reported as a failed explicit root Claude Stop when that same command's receipt confirms retirement
of the observed runtime generation. Failed or unverified cleanup remains an error.
If a failed local startup leaves the session idle,
or a locally owned query remains ready without an active turn, an explicit user Stop can retire
that known generation before Unblock. The idle Stop refuses a newer turn or replacement runtime.
Ordinary idle Stops without an uncertain root Claude send remain no-ops. After a server restart, Unblock may reconcile an
untouched inherited delivery once the new server confirms it owns no live, retained or background
work for that task. This restores delivery; it does not prove that every process from an older
server exited or that its external effects were cancelled. Saint does not automatically resend
the original ambiguous message. This guard applies to ambiguous root Claude sends; child
threads retain their existing manual-abandon behavior without stopping the parent. Child
recovery is not covered by the root-runtime retirement proof.

A Claude steer can wait for permission-mode control or attachment preparation before entering
the native prompt queue. If its original turn ends or the runtime is replaced during that wait,
Saint rejects the unsent steer and preserves the newer session state. The final ownership check
and queue admission run synchronously, so cooperative yielding cannot admit the old steer to a
newer turn. Queued follow-ups retain their normal turn boundary and wait for any replacement turn
to settle.

Codex native resume is confirmed only when the runtime returns the requested thread ID.
If a recoverable resume failure starts a fresh Codex thread instead, Saint treats its native
history as unavailable and carries the stored transcript through the existing bounded recovery
summary. Starting the replacement process alone does not prove that native history was restored.
Recovery remains pending until Codex acknowledges the recap turn, or another provider reports
matching terminal success. Saint then retires the durable recovery marker; rejected
submissions keep it for retry, and an explicit stop discards it.
This applies to every provider after a stored provider change. Delayed recovery
evidence can retire only the provider session generation that accepted the recap,
so an old activity retry cannot discard a newer session's pending transcript.
If the runtime restarts before that evidence is committed, Saint conservatively
retains the recap for the next accepted turn, even when native resume succeeds.

Codex's internal `turn/moderationMetadata` notifications stay in local native event logs
when logging is enabled and do not create conversation activity rows. Actual provider
errors still appear. Previously stored activity rows are preserved.

Codex `guardianWarning` and `warning` notifications appear as runtime warning notices.
Their messages are retained in local thread activities, up to the existing 2,000-character
warning limit, so they remain available after raw runtime events age out. These warnings
remain visible when the provider supplies no turn ID. Routine approved Guardian reviews stay
quiet, and credential values in warning messages and details are redacted before storage.
These warnings do not fail the session or create operational diagnostic incidents.

Runtime events are journaled before live subscribers receive them. Codex and Claude can combine
contiguous assistant-text deltas into one durable event, with a 25 ms admission window, at most
32 KiB of UTF-8 text and 256 source events. A different thread, turn, item, stream kind, or
metadata ends the batch. Tools, reasoning, terminal events and errors flush preceding text
immediately. Native interruption and session teardown begin before waiting for text persistence.
Session teardown and the text drain run concurrently under the old lifecycle generation;
retirement waits for both, and a teardown failure preserves that generation and the accepted text.
Stop, session replacement and graceful shutdown flush before retiring the text's owner.
Conditional Stop records its command identity, original runtime generation and exact provider turn
before sending physical control. A database retry can finish that same retirement, but cannot adopt
a replacement runtime or a later turn in the same runtime. The receipt uses the existing internal
runtime payload; it adds no transport field or database migration. Failed observations remain
retryable or explicitly uncertain rather than being acknowledged as a successful Stop.
If the initial target cannot be saved, Stop is rejected before any adapter call; a new explicit
Stop may observe the current target. Interrupt-only controls for steer and goal fences preserve
queued messages and transcript bootstrap when finishing the same receipt after a retry.
Unknown metadata or nonempty raw payloads retain their original events.

This optimization requires the adapter's explicit `fresh-ids-once` delivery guarantee: each
canonical event gets a fresh local ID and comes from an owned destructive queue. Reconnection
and resubscription never redeliver consumed canonical IDs. Codex mints those IDs around native
notifications; Claude mints them with each event stamp. Other adapters keep each original ID.
A batch retains its first canonical ID and timestamp, and retries exactly the same content
after an uncertain commit. Recovery reads the accepted journal rows with the existing ordered
consumer cursor; a batch is never published before acceptance. Abrupt process death can lose
text still inside the admission window, as it can lose other events not yet accepted.

Checkpoint capture and undo remain ordered for tasks sharing the same physical workspace.
Slow Git work in one workspace leaves other workspaces free to progress. Recovery preserves
completed captures and undo outcomes; an interrupted operation with an uncertain outcome
is reported for inspection instead of automatically changing the workspace again.

Claude's readable reasoning appears as compact progress text between tool actions while it works.
Open a reasoning row to read its available detail. This text comes from the running provider;
Saint does not make another model request to generate it. Models that do not return readable
reasoning continue to show their normal tool activity and assistant messages.
Claude's tool-use summaries also appear as expandable text between tool groups. API retries
show their attempt count and reported delay. Authentication displays its latest state, including
between turns, with a Settings hint when attention is required; raw login output is not shown.
These rows use events already supplied by the provider and do not trigger extra model requests.

The Environment panel's Usage section shows enabled accounts for the active provider, with a
separate row and detail menu for each account. Providers with multiple accounts show account names
beside the provider label. Settings → Usage uses the same account-specific snapshots.
In Settings → Usage → Sidebar usage rings (or directly from the quick customize button at the
bottom of the sidebar rail), all connected accounts appear as rail rings by default, and you can
toggle individual accounts or switch between Both, 5h, and Weekly ring modes without a two-account
cap. Each ring's hover card identifies the account and shows its own usage. The rings use the same
account color dots as the model picker. Existing custom selections keep their chosen accounts.
Temporarily disabled accounts keep their saved selection and reappear when re-enabled.
Usage checks follow each account's configured credentials; unassigned thread telemetry and
provider-wide local totals are not used as a fallback for an individual account.

### Messages during a running turn

`thread.turn.start` with `intoLiveTurn` saves the message, keeps it in the server's queue and offers it
to the running turn. It leaves the queue only when the provider reports that the agent read it, so a
message is never lost or answered twice when the turn ends first.

| Provider    | How the message reaches the turn        | What reports it as read                  |
| ----------- | --------------------------------------- | ---------------------------------------- |
| Claude      | user line on stdin, with its `uuid`     | `command_lifecycle` with state `started` |
| Codex       | `turn/steer` with `clientUserMessageId` | `item/started` with that `clientId`      |
| OpenCode 2  | session prompt with `delivery: "steer"` | `session.inbox.delivered`                |
| OpenCode 1  | not supported; it runs as the next turn | –                                        |
| Antigravity | not supported; it runs as the next turn | –                                        |

`thread.message.send-now` interrupts the running turn and starts the next one with that message. An
unread message is withdrawn from the provider before the interrupt (`cancel_queued` for Claude, the
session inbox for OpenCode 2).

Providers record a tool call that the end of a turn cut off as rejected or aborted, or not at all,
although it may have run. The next message therefore starts with a `<stopped_calls>` note that names
those calls and says their outcome is unknown. This covers turns that were stopped and turns that
failed. A native slash command has to be the whole prompt, so the note goes along with it, and is
said once more with the next message:

| Provider    | How the note reaches a slash command            |
| ----------- | ----------------------------------------------- |
| Claude      | `UserPromptSubmit` hook, as additional context  |
| Codex       | after the command, which it reads as plain text |
| OpenCode    | a text file attached to the command             |
| Antigravity | a second text block of the prompt               |

Commands a CLI runs without the model, such as Claude's `/compact`, and turns in plain CLI mode do
not take the note; the next message has it.

## Fast Tools in the Rust server

Codex, Claude Agent and Antigravity (agy) receive workspace tools through MCP.
Each turn attempt gets a separate token bound to its workspace. The server
revokes it when the attempt ends. Claude receives a temporary MCP configuration
file that the server removes on teardown.

Plan mode and sessions without full access expose repository mapping, code
search, targeted reads, syntax checks and batches of up to 32 calls. Each
batch entry follows the same permission checks. Full access outside plan mode
also enables writes, patches and replacements. Provider approvals still apply.

A batch answers within 330 seconds, before the provider stops waiting for it: it returns what ran and
marks the calls it had no time for.

In a full-access Claude chat outside plan mode:

- **`saint_shell` replaces Claude's Bash** for commands that Claude waits for. It runs your bash or zsh
  in its own process group with the `env` of your Claude settings, can be part of a batch, and stops
  with everything it started when the call is cancelled. Bash stays for background commands, whose
  wake-up, panel and Stop belong to Claude Code, and in agents you define without Saint's tools.
- **On Windows `saint_shell` is Git Bash**, found like Claude Code finds it: `CLAUDE_CODE_GIT_BASH_PATH`,
  the `git` on your path, then the usual folders. Without Git for Windows Claude keeps its own shell.
  The Bash of WSL is never used, and Claude's PowerShell tool stays as it is.
- The tools that read and edit one file also take absolute paths outside the workspace. Files in a
  `.git` folder are refused.
- A `saint_batch` can end the turn with its `reply`, without one more model request, when a check that
  passed followed every edit, other than of `.md` and `.txt` files. A batch without a check can also end it
  when it only changed data such as JSON or YAML, but not a file that decides how the project is built. A
  command that printed nothing counts as an edit, and `node -e` or `node --check` is no check. Reads, failures, new
  diagnostics, command output, a run without tests and a test that failed on purpose and did not pass afterwards always go back to Claude.
- The first message of a new chat brings the text files of a small workspace (at most 60 files and
  48 KB), so Claude need not ask for them. Files that may hold a key or a password are only named.
- `saint_run_check` with `expectFailure` proves that a new test fails before the fix.

Your own rules for Claude's tools go first. Saint reads them from the user, project and managed settings
(on Windows also the `ClaudeCode` policy in the registry), what your organization sends, and enabled plugins:

| Your Claude settings                                                                                                  | What Saint leaves to Claude                                      |
| --------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------- |
| A denied or asked Bash or file rule, or the sandbox                                                                   | Bash, files outside the workspace; no files in the first message |
| A tool hook for Bash, for every tool (`*` or no matcher) or for a pattern; `CLAUDE_CODE_SHELL_PREFIX`                 | Bash                                                             |
| The same kind of hook for Read, Edit, Write, Glob or Grep                                                             | Files outside the workspace; no files in the first message       |
| A `Stop` hook                                                                                                         | The end of the turn, since Claude Code would skip the hook       |
| `--settings`, `--plugin-dir`, `--disallowed…` or Bash in the launch arguments, or a settings file that cannot be read | All of these                                                     |
| A managed profile on a Mac, or settings that a policy helper computes                                                 | All of these                                                     |

Saint does not see two things: what a `SessionStart` hook writes to `CLAUDE_ENV_FILE`, and hooks that a skill or an
agent brings in its own file.

## Keep Saint responsive

Settings → Agent providers → **Keep Saint responsive** is enabled by default.
Saint gives newly launched local agent processes a moderate CPU scheduling priority:
nice +5 on macOS/Linux and Below Normal on Windows. Their children normally inherit it,
including tests, compilers, and browsers. Processes that explicitly change their own priority
can override that inheritance. This does not use background I/O or network throttling.
Resolved native macOS/Linux executables and WSL workspaces adjust nice before executing the agent, so its initial threads
and immediate children inherit the lower priority. Native launches preserve an already lower
inherited priority. Windows applies Below Normal immediately after spawn; a launcher or `.cmd`
shim that creates a child before that call can race the adjustment. The Effect runtime applies
it when its spawner returns, after spawn-event and stream setup; that window remains a Windows
limitation. Changing only the Windows launcher would not change WSL guest scheduling.

The setting is read at process launch; already running agents and their children are not
reprioritized. Restart existing sessions after changing it to apply consistently. Providers
that launch a process per turn pick it up on the next launch.
An externally managed OpenCode server must be configured by its operator.

The Saint server, terminals opened by the user, Git checkpoint helpers, and brief version,
authentication, and dedicated Codex/Claude model-list probes keep their existing priority.
ACP/OpenCode discovery uses the shared agent process/server and retains its agent priority.
Auxiliary Codex/Claude model-generation processes use the agent priority. Priority changes are best effort: an OS
failure is logged and the agent launch continues. Lower CPU priority improves scheduling
under contention; it does not impose a CPU quota or guarantee response times under overload.
Unresolved native executables launch directly to preserve startup errors such as ENOENT;
if that direct launch succeeds, priority is adjusted after spawn as a best-effort fallback.
If the native system `/bin/sh` is unavailable, Saint logs a warning and uses the same
direct-spawn fallback. These fallback paths can race initial threads/children; actual shell-less
Linux images and WSL guests without `/bin/sh` have not been verified.

## What remains provider-owned

The provider still controls:

- Installation
- Authentication
- Account and subscription limits
- Model availability
- Tool behavior
- Permission semantics
- Service availability
- Provider-specific session features

A provider working in its own terminal is an important prerequisite, but not a guarantee that every
provider feature is supported through Saint.

## Connect a provider

1. **Install the official runtime.** Use the provider's official installation instructions.
2. **Open Settings → Providers.** Confirm that the provider is detected and enabled, then select
   its account and choose **Sign in**. Saint starts the provider's authentication flow in the
   account environment. Complete any browser, Apple, enterprise, device-code, or credential prompts.
3. **Check authentication.** Saint rechecks provider status when the login process exits; for
   interactive CLIs, choose **Check authentication** after completing the prompts. A successful
   process exit alone does not establish authentication. A custom executable path is only needed
   when the installation cannot be discovered automatically.
4. **Check model discovery.** Open the model picker and confirm that the expected models and options
   appear. Saint discovers many provider capabilities at runtime; the result can depend on the
   installed CLI version, account, subscription, and provider configuration.
5. **Start a small test task.** Use a harmless objective in a test repository before relying on a
   newly configured provider for important work.

## Enable or disable providers

In **Settings → Providers → Enabled providers**, turn a provider off to hide it
from provider and model pickers, ordering, CLI tools, custom model settings, usage
options, and the plugin library. Its accounts, saved configuration, custom models,
starred models, and existing threads are preserved; running turns are not interrupted.

Expand **Disabled providers** in the same section to turn it back on. Its saved
preferences return, including its position and whether it was hidden from the
provider picker. Enabling a provider does not install its CLI or sign it in.

## Models and effort options

New selections default to **Auto** across chat, automation, flows, and agent tasks. When no effort is selected, Saint leaves it to the provider. Models with multiple reasoning levels offer Auto alongside their specific levels. OpenCode variants remain separate from effort.

Auto reads the words of your message, not its length: a short plain request runs at low, a message
that names hard work (such as a refactoring, a migration, a security audit or a race condition)
at high, and everything else, including a long pasted log or list, at medium. A retry, or a turn after a
failed one, runs one level higher. A message that asks for care (such as "check this carefully" or
`/prove`) runs at least at medium with Claude and at high with other providers. Auto never chooses max,
and `/deep` runs its message at the highest level up to xhigh.

Subagents also run on Auto: Saint picks the effort from the task text for threads created with
`saint_create_thread(s)` and for Claude's own Agent tool. An effort named in the launch, a
`worker-*` type, or a user-defined agent keeps its own setting. When the chat runs at a fixed
effort, the level Saint picks for Claude's Agent tool is never higher than it; a chat on Auto sets
no limit. Codex chooses the effort of its
native subagents itself.

The model picker's **Context Window** row offers every size the model can run with, from 100k up
to its largest. Your choice applies to the chat and is remembered for the next new chat with a
model that has that size; Auto leaves it to the provider. A larger window can use more of your
plan's quota.

| Provider    | Where the sizes come from                   | How Saint applies a choice                                                    |
| ----------- | ------------------------------------------- | ----------------------------------------------------------------------------- |
| Claude      | The CLI, asked per model and kept for a day | When the Claude process starts, see [below](#claude-context-window-selection) |
| Codex       | Its model catalog                           | As its `model_context_window` setting                                         |
| OpenCode    | The model's limits in OpenCode              | In the config of the OpenCode server that Saint starts                        |
| Antigravity | None: the CLI has no setting for it         | Not available                                                                 |

A model with a single size, or one the account cannot use, shows no row. An OpenCode server you
run yourself keeps its own limits. Agents can pass the same choice when they create a thread.

Providers expose different selection models:

- A fixed catalog
- A catalog discovered from the installed runtime
- User-configured custom models
- Reasoning, effort, mode, or variant options
- Account-dependent availability

Saint normalizes these choices into the composer where possible without pretending that every
provider has identical capabilities.

Claude Code may discover a model under an alias while reporting its concrete model ID separately.
For a release newer than Saint's catalog, the picker shows the concrete ID. Agent Gateway accepts
that ID when it resolves to one discovered non-default model; ambiguous IDs require an exact
advertised alias.

Claude effort levels, adaptive-thinking support and fast-mode availability come from the installed
CLI when it supplies that metadata, including for models newer than Saint’s fallback catalog.
When effort is unset, Claude Code keeps its own default. Saint validates explicit effort levels against the session catalog. Older CLIs retain fallback behavior for metadata
fields they omit.

Saint also reads a small published catalog, [`catalog/models.json`](../catalog/models.json) on
`main`, so a new Claude release can be picked before an app release or a CLI update lists it. The
server downloads it at startup and every six hours, keeps the last valid copy in its state directory
and uses that copy offline. The request sends nothing about you. The catalog can only add Claude
model IDs and names: it cannot remove models, move aliases or change the default, and capabilities
come from the newest known model of the same family. A model Claude Code already reports keeps its
discovered entry. **Refresh models** in Settings → Providers → Claude asks every enabled Claude
account again and downloads the catalog.

When the saved login of a Claude account can no longer renew itself, the chat shows **Claude login
expired** with `claude auth login` and a **Run** button. A finished login continues the stopped task
in the same conversation. Accounts that use an API key or an environment token are not affected.

Claude model discovery caches catalogs by the detected CLI version as well as the executable
path. A detected CLI update refreshes the picker even when the path stays the same, including
after a restart. Catalog revalidation uses a temporary Claude process because running sessions
retain the model metadata returned when they initialized. Ordinary picker reads share the
server cache rather than starting a process each time.

Codex plugin catalogs run in a dedicated discovery process scoped to the same working directory,
account, home, configuration, and authentication generation as the request. Discovery stdout
frames have a 32 MiB limit because `plugin/list` is not paginated and catalogs can exceed 16 MiB.
A response beyond that bound fails discovery without stopping a conversation. Conversation stdout
frames and all stdin frames retain the 16 MiB limit.

For Codex, successful model discovery determines the built-in choices, including when the returned
catalog is empty. Models absent from that catalog are not added back from Saint's static list.
Custom models remain available. Until discovery succeeds, Saint uses a static fallback; a failed
refresh keeps the last successful catalog. The shared discovery cache refreshes catalogs in the
background after its thirty-minute fresh window. Opening a provider/account tab in the composer
checks that catalog on demand and delivers any refreshed list directly to the picker. Other tabs
are not refreshed just because the picker opens, and there is no periodic timer for these checks.
Existing models remain visible while checks run silently, without a persistent refresh row.
If a check fails, an inline error offers **Retry**; a successful retry removes the entire row,
including when the catalog has not changed. The server shares concurrent requests, reuses successful
manual retries for at least one minute, and backs off failures. Checks for the viewed account take
priority over queued background catalog loads.
Failed refreshes retain the last successful catalog. Refreshing does not change the
selected model or restart running sessions, and availability still comes from the provider runtime.
Partial or fallback catalogs are retried on demand after a thirty-second cooldown and are never
persisted or substituted for the last complete catalog. The first upgrade to this cache format
discards the old catalog snapshot once, then rediscovers models on demand with the same shared
request and failure limits; accounts, saved models, and sessions are unaffected.

The composer model picker has one tab per connected provider and a Starred tab. Starring a model
saves it together with its current effort, speed, and provider account, so one click (or
`mod+1`…`mod+9` while the picker is open) restores the whole combination, including the account.
Presets of a non-default account show the account name; presets of a removed or disabled account
are hidden. Model cycling prefers the active account's stars. A task that has started stays on its provider: only
that provider's tab and starred entries are offered. Supported provider executables can be pointed
at custom binary locations.

Starred models absent from the current catalog remain saved and can be removed, but cannot be
selected. They become selectable again when discovery or custom model settings add them to the
catalog.

## OpenCode V2

Saint works with the servers of OpenCode 1 and OpenCode 2. It asks the server for `/api/info` first
and then uses the protocol that server speaks, without a setting. Releases 2.0.25 and 2.6.6 were
tested. When its server stops at once, Saint starts it a second time. When the CLI cannot start a server, a full-access turn that does not continue a session
still runs once through `opencode run`; other turns fail with the reason instead of running without
approvals.

Subagents of OpenCode 2 may work in the background. A turn ends when they are done and the main
session has read their results. "Allow for this session" stays within the session; OpenCode itself
would remember it for the whole project.

Preserve the OpenCode account/data directories to retain native session IDs. OpenCode owns
migration of its history and credentials. Saint does not copy provider databases or silently
replace missing resumed sessions. See [OpenCode's migration guide](https://opencode.ai/v2/docs/migrate-v1/).

The task-scoped Agent Gateway retains its existing credentials, capabilities, cancellation,
and ownership checks. V2 uses MCP PUT registration followed by status discovery. Computer
Use still requires a connected gateway on a managed server. V2 execution terminal events,
not individual assistant steps, settle turns; disconnect recovery checks native outcomes and
replays message snapshots before accepting a terminal event. Failed snapshot reads leave the
turn active for recovery to retry.
Rollback commits a cut at a user-turn boundary with provider file restoration disabled because
Saint owns workspace checkpoints.

## Claude Monitor notifications

Claude Monitor can wake a session with output batches that the SDK does not forward.
Saint reads the bounded session-transcript tail to recover those notifications without
splitting the assistant reply. Each notification keeps its timestamp and task identity.
The transcript shows a compact Monitor update or terminal outcome; its output is available
in the shared detail disclosure. Failed and stopped outcomes stay explicit. Updates do not
mean the Monitor finished, and tool-only notifications do not enable assistant auto-follow.

## Provider sessions

Use [Import projects](project-import.md) to bring local Codex and Claude Code projects and
conversations into Saint. The flow links existing folders, merges matching project destinations,
and creates independent conversation copies without replacing your existing Saint work.

Each task owns a provider session.

Codex terminal notifications retain the turn they name. If a legacy completion
fallback has already allowed the next turn to start, a delayed completion, abort,
or terminal error for the previous turn updates its history without settling the
new turn or changing its gateway credential renewal state. A stale terminal also
removes only its old review membership so a later review-exit notification cannot
settle an unrelated new turn.

The session may preserve provider-specific behavior such as:

- Plans
- Tool calls
- Approvals
- Reasoning summaries
- Context usage
- Model changes
- Resume or reconnect behavior
- Provider-native subagents or workflows

Capabilities vary. Do not assume a control available for one provider exists for all of them.

### Provider-native subagents

Each subagent an agent launches, on any provider, gets its own child thread under the task. Its
brief, and any later message its launcher sends it on resume, opens the child thread as a
message marked as sent by the agent. A resumed Claude subagent continues on the same child
thread while its routing identity is retained. Claude bounds each inactive ownership cache to
200 recent entries, keeping live work, nested launchers and unfinished task owners pinned.
If an older identity expired, an explicit native task id on a resume recovers a child under that
identity; the previous child thread and its recorded history remain available. Work a subagent
starts itself (a background command, a monitor, a nested subagent) is recorded on that subagent's
thread; the parent thread keeps only each subagent's own start,
progress and outcome. A nested subagent's thread hangs off the task like the others and records
the subagent that launched it as its source thread. A background subagent's final outcome
(completed, failed or stopped) updates the call that launched it.

Children are named after their description, nickname or brief, never after a provider id.
Codex multi-agent v2 encrypts spawn briefs, so its children are named after their task name and
open without a brief. Saint shows up to 20 provider-native subagents per turn and notes on the
parent thread when more ran.

Antigravity reports only a subagent's commands over ACP, so Saint reads what it writes, thinks and
runs from the transcript the CLI keeps under `antigravity-cli/brain` while the turn runs. When that
transcript is missing, the commands stay in the parent thread.

The parent transcript groups adjacent child launches from the same turn in a compact card at
their launch position; assistant narration separates groups. Cards start collapsed and preserve
each invocation's status, elapsed time, current step and short result. Their compact headers stay
visible after the parent turn ends, including while background children continue working.
While agents are active, an “N agents running” capsule above the composer counts them during
and after the turn; selecting it brings the newest available running card or task into view.
It replaces the duplicate floating running-card chip. In a child thread, it counts that child’s
nested agents, not its siblings. Background commands and monitors remain in the transcript
and sidebar background-work status; they do not count as agents. Stop all stays visible on a live header;
expanded rows show per-child controls, with Message on hover or keyboard focus. The header counts direct children and labels additional nested
subagents separately; their rows start collapsed. The sidebar lists a parent's child threads on
their own lines under its row, collapsed behind a chevron with a "N nested sessions · K failed"
summary; they are also reached from the card, Environment and the Subagents dock. Child threads link back to
their launcher, show agent-sent briefs as cards and mark the completed answer delivered to it.

After a successfully completed Codex turn, Saint retires that turn's internal tool credential.
Once native background work settles, it keeps the app-server process alive, unsubscribes the
native conversation, verifies that Codex unloaded it, and resumes the same conversation with
a fresh credential. The credential is sent through the app-server pipe as thread configuration;
Saint does not put it in the shared Codex config or the child process environment.
This avoids process startup and initialization between ordinary replies while preserving
the rejection of stale tool requests. It still reloads the native conversation and its MCP clients.

If additional native threads remain loaded, native unloading or resume cannot be verified, or
a turn was interrupted, failed, or aborted for inactivity, Saint uses the full process-restart
recovery path. You can continue in the same task. Idle provider processes still shut down after
10 minutes by default.

### Claude Context Window selection

The Context Window selector chooses an override, not a measured context limit. Auto leaves the
window to Claude Code's settings and runtime. Explicit targets are applied when the
Claude process starts. Changing this override resumes the same native conversation in a new
process once it is idle. Model-only changes, non-max effort, thinking and fast mode retain their
existing live controls; max effort also requires a restart.

On Claude CLI 2.1.259 and 2.1.274, the SDK's live `applyFlagSettings` accepts an auto-compact
window without updating the window used by the runtime. Saint therefore never announces that
live setting as applied. A replacement is refused while a turn, background task, workflow,
subagent, approval, question or send preparation is active. The existing session and event
ownership remain intact. Finish that work and retry; the desired selection remains saved.
Persistent TODO entries survive resume and do not by themselves block replacement.

The meter uses fresh runtime reporting for its denominator and percentage. The applied target
comes from the configuration event, including an explicit Auto state; when that history is
unavailable, Saint does not infer a target from a threshold. Output reserves, environment
settings and model caps can make the effective threshold differ from the target (for example,
967k for 1M or 167k for 200k). Old usage is invalidated after a new configuration or compaction.
The composer model button shows the observed budget after the model and effort, for example
`Fable 5.1 High (1M)`. Auto can show `(1M)` when matching-model runtime reporting supports it;
the tooltip still identifies Auto as the target. A pending change shows `(200k · 1M next)`.
A new thread or missing/mismatched runtime provenance shows the explicit choice as `(1M next)`;
an applied target with an unrecognized runtime budget is labeled `(1M target)`, not confirmed.
No budget is inferred from the model catalog. Compact layouts retain the suffix in the button's
title and accessible text alongside the hidden effort. Codex shows its chosen size the same way.
See [Claude context configuration](https://code.claude.com/docs/en/model-config#context-window-and-auto-compaction).

Restart/resume preserves the conversation and Saint's cache observations and counters, but
cannot guarantee a cache hit. The existing large cold-context preflight still applies after
resume. This behavior does not change SDK `snapshot` configuration: enabling prompt recording
with appended system instructions can change instruction freshness on resume and needs separate
validation. See the [implementation plan and evidence](claude-context-switch-plan.md).

### Claude prompt caching and resumed sessions

Saint uses the installed Claude Code runtime through the Agent SDK. Claude owns prompt caching,
session restoration, and automatic compaction. Resuming a saved conversation restores its history;
it does not restore an expired server-side cache. An unchanged prefix can still be reused after a
process restart while its cache remains valid. Leaving a process open does not refresh that cache.

A fresh Claude session becomes resumable only after the runtime emits conversation output.
If a handoff session needs a settings restart before its first message, Saint starts another
fresh session and keeps the prior transcript queued for that message.

The main-conversation cache policy applies to both CLI and SDK turns. The effective lifetime depends
on the account and Claude settings; Saint does not force a lifetime or change the selected model,
effort, or compaction threshold to reduce usage. See Anthropic's
[prompt caching documentation](https://code.claude.com/docs/en/prompt-caching).

Cache observations distinguish input outside the cache, cache reads, and cache writes. These are
token counts, not percentages of an Anthropic subscription allowance. A likely-warm observation is
an estimate, since changes to the model, tools, or conversation can invalidate a previously cached
prefix. Missing information remains unknown. The adapter preserves the last observation alongside
the native resume cursor and incorporates native resume metadata when the runtime provides it.

In a **Full access** Claude chat, Saint keeps shell output from filling the context:

- An output of 8,000 to 30,000 characters is shortened for the model to its start, its end and every
  line that looks like an error. The model can read the rest from Saint, and the conversation still
  shows the whole output. Commands that print content (files, searches, diffs, listings, web pages,
  inline scripts) and failed commands are never shortened. Once the model has gone back for two of
  its last five shortened outputs, Saint stops shortening in that chat until it restarts.
- Claude Code itself tells such a chat that reading files with `cat` or `sed` is fine. Saint's
  instructions say otherwise, and a chat that does it anyway is reminded of `saint_code_read` and
  `saint_code_search`, at most three times.

Compare equivalent CLI, SDK, and Saint runs before attributing a cache miss to the wrapper;
transcript file size and base64 image size are not model token counts.

The first request after a long pause re-caches the full history once. **Ask before resuming a long idle
session** in Settings → Providers → Claude, on by default, adds Claude Code's interactive resume prompt (checked against Claude Code
2.1.296): when Claude's context is at least 100,000 tokens and its last response is at least 70 minutes
old, whatever the cache state, Saint holds the next message a person sends before delivering it to the runtime.
The composer uses Claude Code's wording and choices: **Resume from summary (recommended)** compacts
first when supported, **Resume full session as-is** sends with the full history, and
**Don't ask me again** sends as-is and turns off **Ask before resuming a long idle session** in
Settings → Providers → Claude. **Cancel this send** keeps the message without sending it.
Like Claude Code, which asks only in interactive sessions and never in headless or SDK runs, messages
from agents (such as a coordinator) and automations are never held, and neither is `/compact`.
The held message and attachments survive reconnects and
server restarts; cancelling keeps the message in the conversation. An unresolved request blocks
automatic queue promotion for that task, while other tasks can continue.
Creating a hold and marking its session ready is one atomic operation: a stop, archive, deletion,
or rollback recorded after the original request prevents a delayed cache check from restoring it.

This check also covers long pauses in an existing process. A model change on the next send is not
held by itself, as in Claude Code. Selecting a different model or provider from an existing Claude conversation shows a dismissible
tip above the composer, using the same strip as Auto-fix CI. It appears only for a pending
selection before sending, including follow-ups during an active turn. It disappears once the
composer accepts the message for sending or queues it, or when switching back. A blocked
handoff keeps it available for a later send. The wording distinguishes Claude model changes
from context transferred to another provider; it does not predict a percentage of the
subscription allowance or require confirmation. A pending large-context review takes precedence.
Checking does not switch the native model or overwrite its cache evidence. It uses saved observations because some
Claude runtimes provide their resume hook only after the first prompt has been delivered. Older or
imported sessions without timing evidence remain unknown, so a warning cannot be guaranteed for
them. The check makes no model request to keep a cache warm or measure its state.

The context popover offers **Compact now** when the installed runtime supports `/compact` and the
task is idle. This uses Claude's native summarization with the current model and settings. It can
reduce the history sent after a long pause; it also processes the existing history once, so running
it after the cache expires can itself consume substantial usage. Automatic compaction and the
selected context threshold remain under the existing Claude settings.

**Resume from summary** keeps the held message separate from `/compact`. Saint releases it only
after a matching native compaction boundary and successful completion. Failure or interruption
keeps the message on hold. If delivery is uncertain, Saint does not automatically repeat the send.
See [cache recovery behavior and verification](claude-cache-recovery.md) for the implementation
boundaries and remaining live validation.

### OpenCode

Each turn runs in its own `opencode serve` on a loopback port with a random password, and opens the
thread's OpenCode session again. Models, agents and commands come from such a server too and are
kept for ten minutes. Checked with OpenCode 1.18.31 and 1.19.6.

| Access      | What OpenCode may do                                                             |
| ----------- | -------------------------------------------------------------------------------- |
| Full access | Everything                                                                       |
| Other modes | Asks you first, also for its subagents. "Allow for this session" stays on resume |
| Plan mode   | Reads and searches; everything else is refused                                   |

With a **server URL** set, Saint uses that server instead. It gets no Saint tools, because every
client of the server could use them, and unless the thread has full access its subagents are off,
because only a server that Saint starts can be told to make them ask.

The `opencode` executable resolves from `PATH` first, then the standard install
locations (`~/.opencode/bin`, `~/.bun/bin`, npm/pnpm/yarn global bins, Homebrew,
Volta, asdf, mise, proto, Deno, nvm/fnm). Set an explicit binary path in
provider settings only when the install lives somewhere else entirely.

#### Self-hosted models (Qwen 4 and others)

Saint can use a model you serve yourself, as long as the server has an OpenAI-compatible API: vLLM,
Ollama, llama.cpp or LM Studio, for example. The model runs through OpenCode, so OpenCode must be
installed.

1. In **Settings → Providers → OpenCode**, set **Self-hosted model server URL**. An address without a
   path gets `/v1`, so `http://127.0.0.1:8000` and `http://127.0.0.1:8000/v1` are the same.
2. Set **Self-hosted model server API key** if the server needs one.
3. Pick the model in the OpenCode model list, where it is named as the server names it.

Saint lists the models from `GET /models`. For a model the server does not list, add a custom OpenCode
model `self-hosted/<model id>`. When the server does not answer, OpenCode shows a warning with the reason.

Each OpenCode account can have its own server; the default account's server is used when an account
sets none, always together with the key of the same account. Saint hands the server and key to
OpenCode through environment variables for that turn only and does not change your OpenCode config.
The key is stored in Saint's settings file on the server and is never sent back to the web app.

### Antigravity

Saint runs Antigravity over `agy acp` by default (with `SAINT_ANTIGRAVITY_TRANSPORT=print`
retained as a fallback).

- **Runtime modes**: **Supervised** maps to ACP `default` mode and routes permission requests to
  Saint approval cards. **Auto** maps to ACP `auto` mode (`agy` `1.5.4` or newer when the account
  supports it; otherwise rejected before sending). **Full access** runs in ACP `default` mode while
  Saint automatically approves requests.
- **Plan mode**: Switches ACP mode to `plan`, extracts the plan markdown from `plan.md` artifact
  writes (falling back to the final assistant text), and renders the shared proposed-plan card with
  the **Implement** follow-up action.
- **Skills**: Workspace skills in `<workspace>/.agents` and `<workspace>/_agents` are loaded
  natively by `agy`; home skills (`~/.agents/skills`) and other provider roots are inlined into the
  prompt.
- **Multi-folder projects**: Extra project folders are forwarded through ACP `additionalDirectories`
  on `session/new`, `session/load`, and `session/resume` when advertised in `sessionCapabilities`.
- **Thread import**: Imports existing `agy` CLI sessions by session ID via `session/load` replay
  and resumes them natively via `session/resume`. Import is text-only (images and tool calls stay
  out of scope) and starts a new user message on distinct replayed `messageId`s or assistant
  activity.
- **App-handled slash commands**: `agy acp` sends `/usage`, `/quota`, `/credits`, `/context`,
  `/mcp`, `/model`, `/config` and `/help` to the model as chat, so Saint answers them in the app.
  Each result is a card in the transcript, built from live quota, the thread's context window,
  the MCP servers Saint passed into the session, and Saint's own count of its Antigravity threads.
  The card is stored as a `saint.slash-command.result` thread activity, so it survives reload. If
  one of these commands reaches the server another way (CLI, MCP, queued turn), the adapter
  refuses it instead of forwarding it to the model.

### Claude Artifacts, `/design` and `/slides`

Claude Code keeps [Artifacts](https://code.claude.com/docs/en/artifacts) off by default for Agent
SDK sessions, so `/design` and `/slides` cannot publish until the host opts in. Turn on **Settings →
Providers → Claude → Artifacts, /design and /slides** and start a new session; Saint then launches
Claude with `CLAUDE_CODE_ARTIFACT=1`. Claude's own requirements still apply: a claude.ai login on a
Pro, Max, Team, or Enterprise plan, Claude Code 2.1.234 or later, and an organization policy that
allows Artifacts. While Artifacts are off or unavailable, the composer marks both commands with a
warning that explains what is missing. Published pages are hosted on claude.ai; Claude returns the
link in its reply.

## Provider profiles and terminal commands

Provider settings can define multiple independently routed instances of any supported provider.
Each enabled instance receives a stable command in newly opened or restarted Saint terminals, for
example `claude-work`, `codex-personal`, or `opencode-team`. The command is an executable shim on `PATH`,
not a zsh or bash function, so it behaves consistently from zsh, bash, fish, shell scripts, and
child processes. Bare commands such as `claude` and `codex` keep their existing meaning.

The generated name comes from the provider and stable instance ID. A portable command override can
be configured without tying terminal behavior to the editable display label. Profile shims are
scoped to Saint terminals; Saint does not edit `.zshrc`, `.bashrc`, or other global shell files.

Use **Import directory** in the desktop provider settings to reference an existing provider account
directory. Import is non-destructive: Saint does not move or copy the selected directory. Known
provider roots use their native setting (`CODEX_HOME` or Claude's config
directory); other providers use the profile-directory mapping shown in settings. Remote browser
sessions can create the same profile manually because a browser cannot safely pick a directory on
the server machine.

Saint does not renew Claude logins in the background. Health checks and fallback usage reads ask a
short Claude session that sends no message rather than spawning `claude auth status`.

Sensitive environment values are never serialized into terminal shim files. Directory-backed
authentication works directly. A profile that depends only on a secret environment credential
still works for managed Saint runs, but its named terminal command requires that credential to be
available through a secure runtime mechanism rather than an on-disk shim.

### Sign in from account settings

**Sign in** opens Saint's existing interactive terminal in a settings dialog. It launches the
resolved provider executable directly with the account environment; it does not rely on a profile
shim being available in an external shell. Account edits already being saved settle before launch.
The login runs in an empty directory on the Saint server machine, rather than in your project.
Browser/remote clients still need to complete the provider's browser or device authorization on the
appropriate machine. Saint never submits browser credentials or accepts consent prompts for you.

| Provider    | Entry point           | Human steps                                              |
| ----------- | --------------------- | -------------------------------------------------------- |
| Codex       | `codex login`         | Browser/account authorization                            |
| Claude      | `claude auth login`   | Login method, browser/Apple/organization authorization   |
| Antigravity | `agy`                 | Startup sign-in and any system credential-store consent  |
| OpenCode    | `opencode auth login` | Model provider selection and OAuth or API-key onboarding |

OpenCode accounts configured for an external server
must authenticate on that server; Saint reports this instead of changing a local account.

For local OpenCode sign-in, Saint checks `auth login --help` and adds `--standalone` when supported.
The private login server uses the selected account's home and XDG directories without connecting
to another account's background service. Legacy CLIs keep `auth login`. Authentication terminals
use the embedded renderer's terminal and color capabilities, including when the server inherited
`TERM=dumb` or `NO_COLOR`.

For non-default native Antigravity accounts, the first launch saves isolated home
and credential-directory environment settings so later managed sessions and health checks use the
same account as the login. Imported directories and explicit environment values retain precedence.
These account environments block ambient API credentials; explicitly configured secrets remain
available to managed sessions and the selected login process, and are never written into terminal shims.

On macOS, managed Claude accounts keep the system home and username for Keychain access.
Separate `CLAUDE_CONFIG_DIR` and `CLAUDE_SECURESTORAGE_CONFIG_DIR` values isolate each account;
login, chats, health checks, and usage use the same resolved account directories. Explicit home
overrides remain supported, but a private home can select a different macOS Keychain. Prefer the
system home with separate config and secure-storage directories. Existing credential files are
left in place. If an older sign-in saved credentials under `unknown` or in a private Keychain,
sign in again from the account settings; Saint does not copy or delete Keychain entries.

Claude's account status says **Signed in locally** when the CLI reports stored authentication.
This is not a guarantee that Anthropic will accept the next request. Usage authentication errors
are shown on the matching account in Settings. Inference-only tokens, including tokens from
`claude setup-token`, can run chats without the `user:profile` scope required for live usage.
Tokens injected inside wrapper scripts are not visible to the usage reader.
Restoring an account's appearance and enablement defaults preserves its display name.

**Cancel / close** stops the login process and deletes its terminal history. Sign-in output is kept
in memory while the window is active and is not persisted as a terminal log. Cancellation does not
log out or remove credentials already saved by the provider. Closing errors stay visible and can be
retried. Reconnecting to a completed attempt does not launch it again; use a new **Sign in** attempt
to retry. Saint only reports **Authenticated** when the account's server health check confirms it;
providers without a verifiable login-status probe can continue to show an unknown status.

Entry points checked against provider documentation on 2026-10-02:
[Codex](https://developers.openai.com/codex/cli/reference#codex-login),
[Claude](https://code.claude.com/docs/en/cli-reference),
[Antigravity](https://www.antigravity.google/docs/cli/install/),
[OpenCode](https://opencode.ai/docs/cli/).
Actual provider authentication and packaged Windows behavior require separate qualification; the
launch tests use disposable CLI fixtures and do not authenticate personal accounts.

## Switching providers

A [provider handoff](./core-concepts.md#handoffs) allows another provider to
continue the task and work in the same environment with the context Saint passes to it.

Continue task, workflow resumes, and plan follow-ups use the same handoff eligibility checks
as Send. A refused plan handoff keeps the thread's runtime and interaction modes; a refusal
caused by background tasks uses the existing stop-or-wait notice. Editing a queued message
after a handoff restores the current provider and an access mode it supports.

Use handoffs deliberately. Review the working tree before and after changing providers so ownership
remains clear.

When a provider cannot resume its native conversation, Saint can continue from a bounded transcript
summary. The existing recovery activity reports how many messages that summary omitted or shortened;
expand it to inspect the summary size and preview. Omitted content remains in the Saint conversation.
This fallback does not recreate provider-native tool results, reasoning, or cache state.

**Fresh session from transcript** is the alternative when the copied history would be too large.
The new thread receives one prompt instead of the messages: the path of the source session's
native transcript (Claude Code `projects/*/<session>.jsonl` under the configured or default config
directory, Codex `sessions/**/rollout-*-<thread>.jsonl` under the configured or default Codex home),
the original working directory and branch, and the last request and update. The server locates the
file from the thread's resume cursor (`orchestration.getThreadTranscript`); other providers get the
prompt without a path. See [core concepts](./core-concepts.md#handoffs).

## When a provider is missing

Check these in order:

1. Does the executable run from a fresh terminal?
2. Is the provider authenticated?
3. Is the expected executable on `PATH`?
4. Is a custom binary path configured incorrectly?
5. Does the installed runtime version support the required integration?
6. Does restarting Saint refresh the provider status?
7. Does the provider itself report a service or account error?

Continue with the troubleshooting hub when the
runtime works independently but remains unavailable in Saint.

Use the dedicated [provider guides](./providers.md) for exact
installation, authentication, verification, capabilities, update paths, and provider-specific
failure checks.

## Cancel a blocking question

Blocking questions show **Cancel** whether or not they offer choices. Cancel applies to
the whole pending request, including any later questions in the same set. Once an
answer or cancellation is being submitted, the form disables Cancel until the
request settles. For OpenCode, cancellation uses `question.reject` and answers use `question.reply`.
Requests retain their task and provider-session scope.

## Codex asynchronous questions

On Codex versions and models that expose `request_user_input_async`, Saint shows
a question-mark capsule labeled with the number of questions. Opening it reuses
the same question form as blocking prompts: numbered choices, previous/next
navigation, and a separate text answer. Closing the capsule preserves the current
answer draft. A suggested answer is never submitted automatically. The composer
remains available and the agent can continue working while the question is unanswered.

The shared form keeps blocking prompts' existing auto-advance behavior. Async
questions require an explicit submission and scope keyboard shortcuts to the
opened form, so separate questions and the main composer cannot consume each
other's input.

Questions and submitted answers are stored with the assistant message. Refreshing
or restarting Saint restores that state. Concurrent submissions are admitted once
by the server; a second client refreshes the accepted answer. Normal turn-delivery
errors remain visible on the conversation, as for any other user message.

Rolling back a turn or reverting a checkpoint that removes an answer reopens its
question. Formatted question replies do not offer plain-text edit-and-resend, so
the capsule and the submitted message cannot show different answers. Answer updates
preserve the original assistant message's completion time and turn summary.

### App-server protocol

Verified with codex-cli **0.154.0**, its generated experimental TypeScript schemas,
and an isolated native app-server session:

- `request_user_input_async` is a model-facing tool, not a client RPC. It emits
  `item/started` and `item/completed` for an `agentMessage` with
  `delivery: "async"` and `questions: [{ title, options }]`, and immediately
  returns to the agent. `options` may be null for a free-text-only question.
- The answer is an ordinary user message containing the questions and answers.
  Saint uses its existing turn dispatch: `turn/steer` with `expectedTurnId` while
  a turn is active, and `turn/start` once the turn has finished. The existing
  dispatch path also handles the turn finishing while the answer is being sent.
- This differs from `item/tool/requestUserInput`, which carries a JSON-RPC request
  ID and uses a response with an answer map. Its `isBlocking` field and deprecated
  `autoResolutionMs` do not define the native asynchronous tool's answer path.
  The inline asynchronous cards never enter Saint's pending approval/input queues.
- Saint does not force a model or enable experimental model features. Older
  app-server versions retain their existing text and blocking-question behavior;
  malformed structured questions fall back to the provider's message text.

Scope: native Codex questions in a top-level conversation. Other providers and
subagent question routing are outside this implementation.

Sources: [OpenAI app-server documentation](https://developers.openai.com/codex/app-server),
[upstream asynchronous tool handler](https://github.com/openai/codex/blob/b0d95427c2443e90998f48065902309187564085/codex-rs/core/src/tools/handlers/request_user_input_async.rs).

## Passive results from delegated tasks

When an orchestrator needs delegated results to finish the user's request, it must keep calling
`saint_wait_for_threads` with the returned `runIds` until `allTerminal` is true, then read and
synthesize the results. A timeout reports progress; it is not completion. Native provider
subagents use their provider's own completion mechanism. Neither launching work nor opting
into passive receipts is a substitute for collecting required results before ending the turn.

An authenticated agent can pass `notifyCreatorOnComplete: true` to
`saint_create_thread`, or on individual entries in `saint_create_threads`.
The default is off. The destination is always the authenticated creating task;
there is no destination-ID parameter, and the new task remains standalone.

Saint persists one result for the initial message/run when it completes, fails,
or is interrupted. The creator sees an attributed activity with the child and
run IDs, up to 2,000 characters of final response (with truncation indicated),
and a `saint_read_thread` reference for the full result. Delivery does not start,
queue, steer, or interrupt a creator turn, and does not update human-message
recency. The result is supplied as untrusted reference context on a subsequent
human-started turn; rejected sends retain it, retries keep their assignment, and
uncertain sends remain held by the existing delivery-reconciliation mechanism.
Context is bounded to 16,000 characters per send, so larger fan-outs drain over
subsequent human turns. Native control commands, reviews, and steering do not
consume completion context.

This option covers only the initial delegated run. Approval/question waits and
provider idle alone are not completion. Goals are unsupported: if a goal was
set during the initial run, Saint reports that limitation rather than claiming
the goal finished at an intermediate turn. Later conversational turns do not
produce further notifications. External MCP integrations cannot opt in because
they have no authenticated creating task.

Delivery survives restart and duplicate events. An archived or deleted creator
is not reopened; the result remains in the child and delivery is recorded as
unavailable. Delivery is checked approximately once per second.

## Keep Awake on macOS

Keep Awake is off by default. On supported macOS hosts, Settings can keep the
computer awake either for the server lifetime or while an agent turn is running.
The server owns a `caffeinate -dims -w <server PID>` assertion; switching off or
shutting down terminates it, deleting the last active thread releases its agent
lease, and the native PID watch releases it if the server crashes. It does not change persistent macOS power settings.
