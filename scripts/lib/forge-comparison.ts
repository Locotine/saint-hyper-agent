// Runs what needs GitHub, an editor or a model against fake programs, the same ones for both
// servers. Nothing here reaches a network or an account: the fakes come first on PATH.
import { spawnSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";

type Scenario = {
  home: string;
  call: (
    name: string,
    method: string,
    payload: unknown,
    verify?: (value: unknown) => string | null,
    /** True, or the failure that is the right answer. */
    mustSucceed?: boolean | RegExp,
  ) => Promise<unknown>;
};

const REPOSITORY = "acme/widgets";
const OLDER = "2026-01-02T00:00:00Z";
const NEWER = "2026-01-05T00:00:00Z";
const webUrl = `https://github.com/${REPOSITORY}`;

const pull = {
  __typename: "PullRequest",
  number: 5,
  title: "Fix the widget",
  url: `${webUrl}/pull/5`,
  state: "OPEN",
  isDraft: false,
  createdAt: OLDER,
  updatedAt: NEWER,
  headRefName: "fix",
  baseRefName: "main",
  author: { login: "you", avatarUrl: "https://avatars.githubusercontent.com/u/1" },
  comments: { totalCount: 2 },
  labels: { nodes: [{ name: "bug", color: "ff0000" }] },
  additions: 3,
  deletions: 1,
  mergeable: "MERGEABLE",
  reviewDecision: "REVIEW_REQUIRED",
};
const issue = {
  __typename: "Issue",
  number: 7,
  title: "Broken widget",
  url: `${webUrl}/issues/7`,
  state: "OPEN",
  createdAt: OLDER,
  updatedAt: OLDER,
  author: { login: "me" },
  comments: { totalCount: 1 },
  labels: { nodes: [] },
  assignees: { nodes: [{ login: "me" }] },
};
const rateLimit = { cost: 1, remaining: 4000, resetAt: "2099-01-01T00:00:00Z" };
const thread = {
  isResolved: false,
  comments: {
    nodes: [
      {
        id: "thread-1",
        body: "Rename this",
        path: "a.txt",
        line: 1,
        url: `${webUrl}/pull/5#discussion_r1`,
        createdAt: OLDER,
        author: { login: "rev" },
      },
    ],
  },
};

/** Text of the arguments, and what `gh` answers; the first match is taken. */
const GH_ANSWERS: ReadonlyArray<readonly [string, unknown]> = [
  ["api user", "me\n"],
  ["issue comment", ""],
  ["pr comment", ""],
  ["pr close", ""],
  ["-i repos/", 'HTTP/2.0 200 OK\r\nETag: "one"\r\n\r\n[]'],
  [
    "includeReview",
    {
      data: {
        viewer: { login: "me" },
        rateLimit,
        repository: {
          pullRequests: { totalCount: 60, nodes: [pull] },
          issues: { totalCount: 1, nodes: [issue] },
        },
        reviewRequested: { issueCount: 1, nodes: [{ number: 5 }] },
      },
    },
  ],
  ["mineQuery", { data: { rateLimit, mine: { issueCount: 1, nodes: [issue] } } }],
  [
    "issue(number: $number)",
    {
      data: {
        repository: {
          issue: {
            ...issue,
            body: "It broke.",
            stateReason: null,
            closedAt: null,
            comments: {
              totalCount: 1,
              pageInfo: { hasNextPage: false },
              nodes: [
                {
                  id: "c1",
                  body: "Seen",
                  createdAt: OLDER,
                  url: `${webUrl}/issues/7#issuecomment-1`,
                  author: { login: "you" },
                },
              ],
            },
          },
        },
      },
    },
  ],
  [
    "pr view",
    {
      ...pull,
      body: "Closes #7",
      labels: [{ name: "bug", color: "ff0000" }],
      changedFiles: 1,
      mergeStateStatus: "CLEAN",
      headRefOid: "1".repeat(40),
      isCrossRepository: false,
      maintainerCanModify: false,
      assignees: [],
      reviewRequests: [{ login: "rev" }],
      latestReviews: [],
      commits: [
        {
          oid: "1".repeat(40),
          messageHeadline: "Fix it",
          committedDate: OLDER,
          authors: [{ login: "you", name: "You" }],
        },
      ],
      files: [{ path: "a.txt", additions: 3, deletions: 1 }],
      comments: [{ id: "c1", body: "Later", createdAt: NEWER, author: { login: "me" } }],
      reviews: [
        {
          id: "r1",
          state: "APPROVED",
          body: "Good",
          submittedAt: NEWER,
          author: { login: "rev" },
        },
      ],
      statusCheckRollup: [
        {
          __typename: "CheckRun",
          name: "test",
          status: "COMPLETED",
          conclusion: "SUCCESS",
          detailsUrl: `${webUrl}/actions/runs/1`,
        },
        { __typename: "StatusContext", context: "lint", state: "FAILURE" },
      ],
    },
  ],
  [
    "repo view",
    {
      mergeCommitAllowed: true,
      squashMergeAllowed: true,
      rebaseMergeAllowed: false,
      deleteBranchOnMerge: true,
      viewerDefaultMergeMethod: "SQUASH",
    },
  ],
  [
    "reviewThreads",
    {
      data: {
        repository: {
          pullRequest: { reviewThreads: { nodes: [thread], pageInfo: { hasNextPage: false } } },
        },
      },
    },
  ],
  ["stackEntry", { data: { repository: { pullRequest: { stackEntry: null, stack: null } } } }],
  ["pr diff", "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-one\n+two\n"],
];

const shellQuote = (text: string) => `'${text.replaceAll("'", `'\\''`)}'`;

function install(bin: string, name: string, lines: readonly string[]) {
  fs.writeFileSync(path.join(bin, name), `#!/bin/sh\n${lines.join("\n")}\n`, { mode: 0o700 });
}

/** Writes the fake programs and returns their folder, or null where a shell cannot run them. */
export function installFakePrograms(home: string): string | null {
  if (process.platform === "win32") return null;
  const bin = path.join(home, "fake-bin");
  fs.mkdirSync(bin, { recursive: true });
  const answers = GH_ANSWERS.map(([asked, answer], index) => {
    const file = path.join(bin, `gh-${index}.txt`);
    fs.writeFileSync(file, typeof answer === "string" ? answer : JSON.stringify(answer));
    return `case "$*" in *${shellQuote(asked)}*) cat ${shellQuote(file)}; exit 0;; esac`;
  });
  install(bin, "gh", [
    `case "$*" in *' - '*|*' -') cat > ${shellQuote(path.join(home, "gh-stdin.txt"))};; esac`,
    `case "$*" in 'repo clone '*) git init -q "$5" && git -C "$5" remote add origin "https://github.com/$4.git"; echo 'Receiving objects: 100% (3/3), done.' >&2; exit 0;; esac`,
    ...answers,
    'echo "gh: Not Found (HTTP 404)" >&2',
    "exit 1",
  ]);
  install(bin, "trae", [
    `printf '%s\\n' "$@" > ${shellQuote(path.join(home, "editor.txt"))}.new`,
    `mv ${shellQuote(path.join(home, "editor.txt"))}.new ${shellQuote(path.join(home, "editor.txt"))}`,
  ]);
  const written = path.join(bin, "model.json");
  fs.writeFileSync(
    written,
    JSON.stringify({
      recap: "The widget is fixed.",
      summary: "Renames the widget.",
      isAutomation: true,
      confidence: 0.9,
      language: "en",
      name: "Daily check",
      taskPrompt: "Check the widget",
      schedule: { type: "daily", timeOfDay: "09:00", timezone: "UTC" },
      mode: "standalone",
      maxIterations: null,
      completionPolicy: { type: "none" },
      missingFields: [],
      needsConfirmation: true,
      reason: null,
    }),
  );
  install(bin, "fake-codex", [
    `[ "$1" = --version ] && { echo 'codex-cli 0.150.0'; exit 0; }`,
    "cat > /dev/null",
    `while [ $# -gt 0 ]; do [ "$1" = --output-last-message ] && cat ${shellQuote(written)} > "$2"; shift; done`,
  ]);
  return bin;
}

export async function compareForge({ home, call }: Scenario): Promise<void> {
  const bin = path.join(home, "fake-bin");
  if (!fs.existsSync(bin)) return;
  const cwd = path.join(home, "widgets");
  fs.mkdirSync(cwd);
  const git = (...args: string[]) => spawnSync("git", args, { cwd });
  git("init", "-q", "-b", "main");
  git("remote", "add", "origin", `${webUrl}.git`);
  fs.writeFileSync(path.join(cwd, "a.txt"), "one\n");
  git("add", "-A");
  git("-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "-m", "one");

  const createdAt = new Date().toISOString();
  const projectId = crypto.randomUUID();
  await call(
    "create GitHub project",
    "orchestration.dispatchCommand",
    {
      type: "project.create",
      commandId: crypto.randomUUID(),
      projectId,
      title: "Widgets",
      workspaceRoot: cwd,
      createdAt,
    },
    undefined,
    true,
  );
  const pullRequest = { projectId, repository: REPOSITORY, number: 5 };
  const anIssue = { projectId, repository: REPOSITORY, number: 7 };
  const works = (name: string, method: string, payload: unknown, value?: Check) =>
    call(name, method, payload, value, true);
  type Check = (value: unknown) => string | null;
  const refused = (name: string, method: string, payload: unknown, reason: RegExp) =>
    call(name, method, payload, undefined, reason);

  await works("inbox with pull requests and issues", "githubInbox.list", { state: "open" }, (it) =>
    (it as { items: unknown[] }).items.length === 2 ? null : "expected both items",
  );
  await works("issue detail", "githubInbox.issueDetail", anIssue);
  const body = "A comment\nin two lines";
  const posted: Check = () =>
    fs.existsSync(path.join(home, "gh-stdin.txt")) &&
    fs.readFileSync(path.join(home, "gh-stdin.txt"), "utf8") === body
      ? null
      : "comment not sent";
  await works("issue comment", "githubInbox.issueComment", { ...anIssue, body }, posted);
  await works("pull request detail", "pullRequests.detail", pullRequest);
  await works("pull request diff", "pullRequests.diff", pullRequest);
  fs.rmSync(path.join(home, "gh-stdin.txt"), { force: true });
  await works("pull request comment", "pullRequests.comment", { ...pullRequest, body }, posted);
  await works("close pull request", "pullRequests.action", { ...pullRequest, action: "close" });
  await refused(
    "merge with a method the repository refuses",
    "pullRequests.action",
    { ...pullRequest, action: "merge", mergeMethod: "rebase" },
    /does not allow the rebase merge method/,
  );
  await refused(
    "detail of a foreign repository",
    "pullRequests.detail",
    { ...pullRequest, repository: "acme/foreign" },
    /does not belong to the selected project/,
  );
  await works("pull request snapshot", "git.pullRequestSnapshot", {
    cwd,
    reference: `${webUrl}/pull/5`,
  });

  const provision = {
    operationId: "clone-1",
    repository: "acme/cloned",
    destinationParent: home,
    directoryName: "cloned",
    commandId: crypto.randomUUID(),
    projectId: crypto.randomUUID(),
    newProjectSpaceId: null,
    defaultModelSelection: { provider: "codex", model: "gpt-5.5" },
    createdAt,
  };
  const method = "projects.provisionFromGitHub";
  await works("clone a GitHub project", method, provision, () =>
    fs.existsSync(path.join(home, "cloned", ".git")) ? null : "nothing was cloned",
  );
  const again = { commandId: crypto.randomUUID(), projectId: crypto.randomUUID() };
  await works("reuse a cloned project", method, { ...provision, ...again });
  await refused(
    "clone over another repository",
    method,
    { ...provision, ...again, directoryName: "widgets" },
    /^DESTINATION_CONFLICT:/,
  );
  await refused(
    "clone an invalid repository",
    method,
    { ...provision, repository: "no repository" },
    /^INVALID_REPOSITORY:/,
  );

  const opened = path.join(home, "editor.txt");
  const target = `${path.join(cwd, "a.txt")}:1:2`;
  await works("open in an editor", "shell.openInEditor", { cwd: target, editor: "trae" });
  for (let turn = 0; turn < 100 && !fs.existsSync(opened); turn += 1) await Bun.sleep(20);
  await works("the editor got the position", "git.githubRepository", { cwd }, () =>
    fs.existsSync(opened) && fs.readFileSync(opened, "utf8") === `--goto\n${target}\n`
      ? null
      : "the editor was not started with the position",
  );
  await refused(
    "open in a missing editor",
    "shell.openInEditor",
    { cwd, editor: "android-studio" },
    /Editor command not found/,
  );

  const writer = "fake-writer";
  const update = (config: unknown) =>
    call("choose the fake model", "server.updateSettings", { providerInstances: config });
  const homePath = path.join(home, "writer-codex");
  fs.mkdirSync(homePath);
  // A model of one's own needs no Codex login.
  fs.writeFileSync(
    path.join(homePath, "config.toml"),
    'model_provider = "own"\n[model_providers.own]\nname = "Own"\nbase_url = "http://127.0.0.1:9/v1"\n',
  );
  const binaryPath = path.join(bin, "fake-codex");
  const driver = { driver: "codex", enabled: true, config: { binaryPath, homePath } };
  await update({ [writer]: driver });
  const textGenerationModelSelection = {
    instanceId: writer,
    provider: "codex",
    model: "gpt-5.5",
  };
  fs.writeFileSync(path.join(cwd, "a.txt"), "two\n");
  await works("summarize a diff", "git.summarizeDiff", { cwd, textGenerationModelSelection });
  await works("write a recap", "server.generateThreadRecap", {
    cwd,
    newMaterial: "User: fix it",
    textGenerationModelSelection,
  });
  await works("read an automation request", "server.generateAutomationIntent", {
    cwd,
    message: "Check the widget every day at 9",
    nowIso: OLDER,
    textGenerationModelSelection,
  });
  await update({});

  // Codex refuses to start without its folder.
  fs.mkdirSync(path.join(home, "codex"), { recursive: true });
  await refused(
    "reset credit without an account",
    "server.consumeCodexResetCredit",
    { accountId: "nobody", idempotencyKey: "one" },
    /^error: .*Codex/i,
  );
  // An unknown account is refused before any updater could run.
  await refused(
    "update an unknown account",
    "server.updateProvider",
    { provider: "codex", instanceId: "missing-account" },
    /Provider instance is not configured/,
  );
  await call("stop a server that is gone", "server.stopLocalServer", { pid: 4_194_303, port: 9 });
}
