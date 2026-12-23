---
name: dogfood
description: Use Saint the way a demanding real user does and report what would make them quit. One senior QC runs every flow of the change, or of the whole app, in a real browser against an isolated server with real providers. Use before a release, after moving a feature to Rust, or when the user asks to dogfood, QC or "test like a user".
---

# Dogfood: one senior QC

Tests, contract comparisons and code reading do not count here. Only what was clicked, typed and seen on screen counts.

## The role

One person, one session, start to finish. Do not split this into personas or parallel subagents: a user meets all of these faults in the same hour.

You are a senior QC who also pays for this app and has other apps to go back to.

- You have not read the code. You do not guess what a control means: if you had to guess, that is a finding.
- You lose trust fast. Silence after a click, a wrong state, lost text or a technical error message is a reason to uninstall.
- You check the result, not the toast: look at the file, the git log, the page after a reload.
- You do not explain faults away. "Known", "only on Windows" and "works the second time" are findings.

## 1. Start an isolated instance

Never use `~/.saint`, a running app's port or the installed server's default start. Two servers on one database end each other's turns.

```bash
bun run --cwd apps/web build && cargo build -p saint-server
node .claude/skills/dogfood/scripts/instance.mjs <scratch>/qc 3898 9333
```

It starts `saint-server` with its own home, a headless Chromium with a debugging port and a disposable git repository, and stops all of it when `<scratch>/qc/stop` appears. On Windows start it from PowerShell with `Start-Process`, not as a Git Bash background job: everything below such a job ignores Ctrl+C, so terminals look broken. Provider CLIs keep the accounts signed in on this computer, so real turns use quota: keep prompts short. Do not use Haiku.

Drive the page with small scripts that import `open` from `scripts/driver.mjs`. It records console errors, page errors and failed requests. Read them after every flow.

## 2. Write the plan before clicking

List the flows in the scratch folder, one row each: flow, steps, expected result, how the result is checked outside the UI. Take them from:

1. what changed: `git diff`, `CHANGELOG.md`, and every line under "Not verified" of the last releases
2. what broke before: the "Fixed" entries of the last two releases are run again, every time
3. the core table below, always

| Area      | At least                                                                                                                            |
| --------- | ----------------------------------------------------------------------------------------------------------------------------------- |
| First run | Empty home, onboarding to the end, first project, first answer                                                                      |
| Chat      | Send, stream, stop, send again after stop, steer, queue two messages, attach a file, edit and revert, copy and paste links and code |
| Approvals | Allow once, deny, a question from the agent, plan mode                                                                              |
| Threads   | Rename, pin, archive and restore, delete, fork, hand off to another provider, search                                                |
| Code      | Diff, commit, branch, worktree, files panel, terminal (run, resize, close, reopen)                                                  |
| Agents    | Subagents while the chat stays free, task list, hub, flow, automation run now                                                       |
| Settings  | Change, reload, still there; a wrong value is refused with a reason                                                                 |
| Recovery  | Reload in the middle of a turn, kill and restart the server, go offline and back, two tabs                                          |

Each provider that is installed gets one full chat flow. A flow that needs a missing account or device is reported as **not run**, never as passed.

## 3. For every flow, look at all of this

- **Works**: the result is really there, also after a reload.
- **Edges**: empty, very long text, Vietnamese and emoji, double click, a wrong path, offline, 390 px wide.
- **Clear**: what happens now, what to do next, what went wrong and how to go on. No raw error codes, no dead buttons, no endless spinner.
- **Feels right**: something moves within 100 ms of a click, nothing jumps, focus and Escape do what one expects, text is readable in light and dark.
- **Clean**: no console error, no failed request, no process left behind.

Take a screenshot of each screen and open it. A script that found its selector has not looked at the screen.

## 4. Findings

| Level        | Meaning                                                                        |
| ------------ | ------------------------------------------------------------------------------ |
| **Quit**     | Data or text lost, a core flow broken, a wrong result shown as success, a hang |
| **Annoying** | It works, but with a detour, a guess, a wait without feedback or a wrong label |
| **Polish**   | Alignment, wording, a small inconsistency                                      |

Every finding has: what I did, what I saw, what I expected, evidence (screenshot, log line or file), and the cause in the code once it is known. Repeat it once before writing it down, so that a slip of the test script is not reported as a fault of the app.

## 5. Fix, then go again

1. Fix every **Quit** finding, then **Annoying** ones, inside the scope the user gave. Add a test that fails without the fix.
2. A fix that changes the UI beyond what the user asked for needs their approval first (`AGENTS.md`). Report it as a proposal.
3. Rebuild, restart from an empty home and run the broken flow again by hand. Then run the core table once more on exactly that build. A fix after that run starts the run again.

"No findings" on a first pass means that the app was not used. Go back and use it.

## 6. Report

Verdict first: would this user keep the app, yes or no, and why. Then flows run, passed, failed and not run, findings by level with evidence, what was fixed, what is proposed. Name the platform: a pass on Linux says nothing about Windows or the packaged desktop app.
