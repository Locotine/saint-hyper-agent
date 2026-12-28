//! Stacked actions against real repositories, with a fake `gh` and a fake Codex.
use super::*;
use crate::rpc::{
    server_and_provider::{save_settings, tests::isolated_state},
    Scratch,
};
use std::{os::unix::fs::PermissionsExt, path::Path, process::Command};

struct Checkout {
    root: Scratch,
    state: Arc<AppState>,
    env: HashMap<String, String>,
}

fn sh(cwd: &Path, script: &str) -> String {
    let done = Command::new("sh")
        .args(["-ec", script])
        .current_dir(cwd)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&done.stdout).trim().to_owned();
    assert!(
        done.status.success(),
        "{script}\n{text}\n{}",
        String::from_utf8_lossy(&done.stderr)
    );
    text
}

impl Checkout {
    /// `main` with one commit, published to a bare `origin`.
    fn new() -> Self {
        let mut root = Scratch::create("git-action-test").unwrap();
        // The shell's `pwd` is the real path, which on macOS is not the one of the temp folder.
        root.0 = root.0.canonicalize().unwrap();
        let (state, _) = isolated_state();
        // No account answers unless a test installs one.
        let codex = root.0.join("missing-codex");
        save_settings(
            &state,
            &json!({"providers":{"codex":{"binaryPath":codex}},
            "textGenerationModelSelection":{"provider":"codex","model":"fixture"}}),
        )
        .unwrap();
        sh(
            &root.0,
            "mkdir bin repo; git init -q --bare -b main origin.git; cd repo; git init -q -b main
             git config user.name t; git config user.email t@example.invalid
             git remote add origin ../origin.git; echo one > a.txt; mkdir .github
             printf '## Why\\n' > .github/pull_request_template.md
             git add -A; git commit -qm 'docs: first'; git push -qu origin main; git remote set-head origin main",
        );
        let path = format!(
            "{}:{}",
            root.0.join("bin").display(),
            std::env::var("PATH").unwrap()
        );
        let env = HashMap::from([("PATH".to_owned(), path)]);
        Self { root, state, env }
    }

    fn repo(&self) -> std::path::PathBuf {
        self.root.0.join("repo")
    }

    fn git(&self, script: &str) -> String {
        sh(&self.repo(), script)
    }

    fn install(&self, name: &str, script: &str) {
        let file = self.root.0.join("bin").join(name);
        std::fs::write(&file, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
        // Another test may fork while the script is still open for writing.
        std::thread::sleep(Duration::from_millis(50));
    }

    /// Codex that keeps the prompt and schema it was given, and gives `answer`.
    fn install_codex(&self, answer: &str) {
        let root = self.root.0.display();
        self.install(
            "codex",
            &format!(
                "cat > '{root}/prompt'\nwhile [ \"$1\" != --output-schema ]; do shift; done\n\
                 cp \"$2\" '{root}/schema'\necho '{answer}' > \"$4\""
            ),
        );
        let account = self.root.0.join("account");
        std::fs::create_dir_all(&account).unwrap();
        std::fs::write(account.join("auth.json"), r#"{"OPENAI_API_KEY":"k"}"#).unwrap();
        let codex = json!({"binaryPath":self.root.0.join("bin/codex"),"homePath":account});
        let settings = json!({"providers":{"codex":codex},
            "textGenerationModelSelection":{"provider":"codex","model":"fixture"}});
        save_settings(&self.state, &settings).unwrap();
    }

    fn payload(&self, action: &str, more: Value) -> Value {
        let mut payload = json!({
            "actionId": uuid::Uuid::new_v4().to_string(), "cwd": self.repo(), "action": action,
        });
        payload
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        payload
    }

    async fn run(&self, action: &str, more: Value) -> (Result<Value, String>, Vec<Value>) {
        let payload = self.payload(action, more);
        let (out_tx, mut out) = mpsc::channel(1024);
        let publisher = Publisher::Direct {
            request_id: "1".into(),
            out_tx,
            base: payload.clone(),
        };
                let cwd = payload["cwd"].as_str().unwrap().to_owned();
        let git = Git {
            cwd: &cwd,
            env: &self.env,
        };
        let mut run = Run {
            state: &self.state,
            payload: &payload,
            git,
            publisher: &publisher,
            phase: None,
        };
        let done = run.all().await.map_err(|failure| failure.message);
        let mut events = Vec::new();
        while let Ok(message) = out.try_recv() {
            let message: Value = serde_json::from_str(&message).unwrap();
            events.extend(message["values"].as_array().unwrap().iter().cloned());
        }
        (done, events)
    }
}

/// The project is a folder inside a larger repository.
#[tokio::test]
async fn a_project_in_a_subfolder_commits_what_it_shows_and_nothing_else() {
    let checkout = Checkout::new();
    checkout.git(
        "mkdir -p packages/app; echo one > 'packages/app/[b].txt'; git add -A; git commit -qm app
         echo two > 'packages/app/[b].txt'; echo new > packages/app/b.txt; echo two > a.txt
         git add a.txt",
    );
    let app = checkout.repo().join("packages/app");
    let shown = saint_git::git_workspace_status(&app).unwrap().entries;
    assert_eq!(shown[0].path, "[b].txt");
    let committed = || checkout.git("git show --format= --name-only");

    let picked = json!({"cwd":app,"commitMessage":"picked","filePaths":[shown[0].path]});
    checkout.run("commit", picked).await.0.unwrap();
    assert_eq!(committed(), "packages/app/[b].txt");

    checkout.git("git add a.txt");
    let all = json!({"cwd":app,"commitMessage":"all"});
    checkout.run("commit", all).await.0.unwrap();
    assert_eq!(committed(), "packages/app/b.txt");
    assert_eq!(checkout.git("git status --porcelain"), "M a.txt");
}

#[tokio::test]
async fn only_selected_files_are_committed_and_hooks_are_reported() {
    let checkout = Checkout::new();
    checkout.git(
        "echo x > 'b[1].txt'; echo y > b1.txt; echo z > staged.txt; git add staged.txt; rm a.txt
         printf '#!/bin/sh\\nsleep 0.3\\necho checking\\n' > .git/hooks/pre-commit; chmod +x .git/hooks/pre-commit",
    );
    let selected = json!({"filePaths":["b[1].txt","a.txt"],"commitMessage":"Pick two\n\nWhy not"});
    let (done, events) = checkout.run("commit", selected).await;
    let done = done.unwrap();
    assert_eq!(done["commit"]["subject"], "Pick two");
    assert_eq!(
        done["commit"]["commitSha"],
        checkout.git("git rev-parse HEAD")
    );
    assert_eq!(done["push"]["status"], "skipped_not_requested");
    assert_eq!(
        checkout.git("git show --format=%b --name-status HEAD"),
        "Why not\n\n\nD\ta.txt\nA\tb[1].txt"
    );
    assert_eq!(
        checkout.git("git status --porcelain"),
        "?? b1.txt\n?? staged.txt"
    );
    let kinds: Vec<&str> = events
        .iter()
        .map(|event| event["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds[..4],
        [
            "action_started",
            "phase_started",
            "hook_started",
            "hook_output"
        ]
    );
    assert_eq!(
        (&events[3]["text"], &events[3]["hookName"]),
        (&json!("checking"), &json!("pre-commit"))
    );
    let finished = events
        .iter()
        .find(|event| event["kind"] == "hook_finished")
        .unwrap();
    assert_eq!(finished["exitCode"], 0);
    // A busy computer notices the start of the hook late.
    assert!(
        finished["durationMs"].as_u64().unwrap() >= 50,
        "{finished}"
    );

    checkout.git("printf '#!/bin/sh\\necho bad style >&2\\nexit 3\\n' > .git/hooks/pre-commit");
    let (failed, _) = checkout.run("commit", json!({"commitMessage":"No"})).await;
    assert!(failed.unwrap_err().contains("bad style"));
}

#[tokio::test]
async fn a_shown_signature_does_not_get_into_a_branch_name() {
    let checkout = Checkout::new();
    // Git reports on any signature, valid or not, so the test needs no key.
    checkout.git(
        "git commit -q --allow-empty -m 'Add search'
         { git cat-file commit HEAD | sed '/^$/,$d'
           printf 'gpgsig -----BEGIN SSH SIGNATURE-----\\n AAAA\\n -----END SSH SIGNATURE-----\\n\\nAdd search\\n'
         } > .git/signed
         git update-ref HEAD $(git hash-object -t commit -w .git/signed)
         git config log.showSignature true",
    );
    assert!(checkout.git("git log -1 --format=%s 2>&1") != "Add search");
    let (done, _) = checkout.run("push", json!({"featureBranch":true})).await;
    assert_eq!(done.unwrap()["branch"]["name"], "feature/add-search");
}

#[tokio::test]
async fn a_commit_without_a_message_is_worded_by_the_model_or_its_files() {
    let checkout = Checkout::new();
    checkout.git("echo two >> a.txt");
    let (done, events) = checkout.run("commit", json!({})).await;
    assert_eq!(done.unwrap()["commit"]["subject"], "Update a.txt");
    assert_eq!(events[1]["label"], "Generating commit message...");
    let (done, _) = checkout.run("commit", json!({})).await;
    assert_eq!(
        done.unwrap()["commit"],
        json!({"status":"skipped_no_changes"})
    );

    checkout.install_codex(r#"{"subject":"feat: three.","body":"- adds","branch":"Three lines"}"#);
    checkout.git("echo three >> a.txt; git branch feature/three-lines");
    let (done, _) = checkout.run("commit", json!({"featureBranch":true})).await;
    let done = done.unwrap();
    assert_eq!(
        done["branch"],
        json!({"status":"created","name":"feature/three-lines-2"})
    );
    assert_eq!(
        checkout.git("git log -1 --format=%B; git branch --show-current"),
        "feat: three\n\n- adds\n\nfeature/three-lines-2"
    );
    let prompt = std::fs::read_to_string(checkout.root.0.join("prompt")).unwrap();
    assert!(
        prompt.contains("docs: first") && prompt.contains("+three"),
        "{prompt}"
    );
    let schema = std::fs::read_to_string(checkout.root.0.join("schema")).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&schema).unwrap()["required"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

/// Lists what `gh pr create` opened, and writes down how it was called.
const GH: &str = r#"cd "$(dirname "$0")/.."
echo "$*" >> gh.log
case "$1 $2" in
"repo view") echo main ;;
"pr list") case "$*" in *--head*) cat open.json 2>/dev/null || echo '[]' ;; *) echo '[{"title":"Old title"}]' ;; esac ;;
"pr create") while [ "$1" != --body-file ]; do shift; done; cp "$2" body.md
  echo '[{"number":7,"title":"T","url":"https://github.com/o/r/pull/7","baseRefName":"main","headRefName":"feature/topic"}]' > open.json ;;
*) exit 9 ;;
esac"#;

#[tokio::test]
async fn an_action_goes_from_changes_to_a_pull_request() {
    let checkout = Checkout::new();
    checkout.install("gh", GH);
    checkout.git("echo two >> a.txt");
    let asked = json!({"featureBranch":true,"prTitle":"Topic","prBody":"Body","prDraft":true});
    let (done, events) = checkout.run("commit_push_pr", asked).await;
    let done = done.unwrap();
    assert_eq!(
        events[0]["phases"],
        json!(["branch", "commit", "push", "pr"])
    );
    assert_eq!(
        done["push"],
        json!({"status":"pushed","branch":"feature/topic",
        "upstreamBranch":"origin/feature/topic","setUpstream":true})
    );
    assert_eq!(
        (&done["pr"]["status"], &done["pr"]["number"]),
        (&json!("created"), &json!(7))
    );
    assert_eq!(
        std::fs::read_to_string(checkout.root.0.join("body.md")).unwrap(),
        "Body"
    );
    let log = std::fs::read_to_string(checkout.root.0.join("gh.log")).unwrap();
    assert!(log.contains("pr create --base main --head feature/topic --title Topic --body-file"));
    assert!(log.contains("--draft"));
    let (again, events) = checkout.run("create_pr", json!({})).await;
    assert_eq!(again.unwrap()["pr"]["status"], "opened_existing");
    assert_eq!(events[0]["phases"], json!(["pr"]));

    std::fs::remove_file(checkout.root.0.join("open.json")).unwrap();
    let (unworded, _) = checkout.run("create_pr", json!({})).await;
    assert!(unworded
        .unwrap_err()
        .starts_with("Text generation failed in generatePrContent"));
    checkout.install_codex(r###"{"title":"Topic two","body":"## Why"}"###);
    let (worded, _) = checkout.run("create_pr", json!({"prTitle":"Mine"})).await;
    assert_eq!(worded.unwrap()["pr"]["status"], "created");
    assert_eq!(
        std::fs::read_to_string(checkout.root.0.join("body.md")).unwrap(),
        "## Why"
    );
    let prompt = std::fs::read_to_string(checkout.root.0.join("prompt")).unwrap();
    assert!(
        prompt.contains("untrusted data):\n\"## Why\"") && prompt.contains("+two"),
        "{prompt}"
    );
    assert!(prompt.contains("Old title"));
}

#[tokio::test]
async fn unsafe_requests_are_refused_and_moved_commits_leave_their_branch() {
    let checkout = Checkout::new();
    checkout.git("echo two >> a.txt; git commit -qam 'feat: two'; echo dirty >> a.txt");
    let (refused, _) = checkout.run("push", json!({})).await;
    assert!(refused
        .unwrap_err()
        .ends_with("Commit or stash local changes before pushing."));
    let moved = json!({"featureBranch":true,"allowDirtyWorkingTree":true});
    let (done, _) = checkout.run("push", moved).await;
    assert_eq!(done.unwrap()["branch"]["name"], "feature/feat-two");
    assert_eq!(checkout.git("git log --format=%s main"), "docs: first");
    assert_eq!(
        checkout.git("git log -1 --format=%s origin/feature/feat-two"),
        "feat: two"
    );
    assert_eq!(checkout.git("git status --porcelain"), "M a.txt");

    let (same, _) = checkout
        .run("push", json!({"allowDirtyWorkingTree":true}))
        .await;
    assert_eq!(same.unwrap()["push"]["status"], "skipped_up_to_date");
    // A topic that merely tracks main must not land on it.
    checkout.git("git checkout -q .; git checkout -qb topic origin/main; echo 3 > c; git add c; git commit -qm c");
    let (tracked, _) = checkout.run("push", json!({})).await;
    assert!(tracked.is_err());
    assert_eq!(
        checkout.git("git ls-remote origin main | cut -f1"),
        checkout.git("git rev-parse main")
    );
    checkout.git("git checkout -q --detach");
    let (detached, _) = checkout.run("push", json!({})).await;
    assert!(detached
        .unwrap_err()
        .ends_with("Cannot push from detached HEAD."));
}

#[tokio::test]
async fn reconnecting_watches_the_action_instead_of_repeating_it() {
    let checkout = Checkout::new();
    checkout.git(
        "echo two >> a.txt; printf '#!/bin/sh\\nsleep 1\\n' > .git/hooks/pre-commit; chmod +x .git/hooks/pre-commit",
    );
    let ask = |payload: Value| {
        let (out_tx, mut out) = mpsc::channel(1024);
        let work = stream(checkout.state.clone(), payload, "1".into(), out_tx, None);
        let read = async move {
            let mut messages = Vec::new();
            while let Some(message) = out.recv().await {
                messages.push(serde_json::from_str::<Value>(&message).unwrap());
            }
            messages
        };
        async move { tokio::join!(work, read).1 }
    };
    let mut payload =
        checkout.payload("commit", json!({"commitMessage":"Once","recoverable":true}));
    let first = ask(payload.clone());
    // The connection drops while the hook runs.
    assert!(tokio::time::timeout(Duration::from_millis(600), first)
        .await
        .is_err());
    payload["resume"] = json!(true);
    for _ in 0..2 {
        let seen = ask(payload.clone()).await;
        let last = seen.last().unwrap();
        assert_eq!(last["exit"]["_tag"], "Success", "{seen:?}");
        let finished = &seen[seen.len() - 2]["values"][0];
        assert_eq!(finished["result"]["commit"]["subject"], "Once");
    }
    assert_eq!(checkout.git("git log --format=%s"), "Once\ndocs: first");
    let error = |seen: Vec<Value>| seen[0]["exit"]["cause"][0]["error"]["message"].to_string();
    payload["commitMessage"] = json!("Twice");
    assert!(error(ask(payload.clone()).await).contains("reused with different inputs"));
    payload["actionId"] = json!("never-started");
    assert!(error(ask(payload).await).contains("result is unavailable"));
}

/// Answers for the pull request in `pull.json`, whose head repository is at `head.git`.
const PULL_GH: &str = r#"root="$(cd "$(dirname "$0")/.." && pwd)"
echo "$*" >> "$root/gh.log"
case "$1 $2" in
"pr view") cat "$root/pull.json" ;;
"repo view") [ -d "$root/head.git" ] || exit 1; echo "{\"url\":\"$root/head.git\",\"sshUrl\":\"$root/head.git\"}" ;;
"pr checkout") git checkout -q -B picked ;;
*) exit 9 ;;
esac"#;

impl Checkout {
    fn pull(&self, number: u64, branch: &str, fork: bool) {
        let owner = if fork { "forker" } else { "o" };
        let pull = json!({"number":number,"title":"T","state":"OPEN","baseRefName":"main",
            "url":format!("https://github.com/o/r/pull/{number}"),"headRefName":branch,
            "isCrossRepository":fork,"headRepositoryOwner":{"login":owner},
            "headRepository":{"name":"r","nameWithOwner":format!("{owner}/r")}});
        std::fs::write(self.root.0.join("pull.json"), pull.to_string()).unwrap();
    }

    async fn open_pull(&self, mode: &str) -> Result<(String, Option<String>), String> {
        let payload = json!({"cwd":self.repo(),"reference":"#5","mode":mode});
        let opened = pull_request_thread::prepare_with(&self.state, &payload, &self.env).await;
        let opened = opened.map_err(|error| error.message)?;
        let worktree = opened["worktreePath"].as_str().map(str::to_owned);
        Ok((opened["branch"].as_str().unwrap().to_owned(), worktree))
    }
}

#[tokio::test]
async fn a_pull_request_from_a_fork_opens_apart_from_the_users_branch() {
    let checkout = Checkout::new();
    checkout.install("gh", PULL_GH);
    sh(
        &checkout.root.0,
        "git clone -q --bare origin.git head.git; git clone -q head.git fork; cd fork
         git config user.name f; git config user.email f@example.invalid
         echo theirs > theirs.txt; git add -A; git commit -qm theirs; git push -q origin main",
    );
    checkout.pull(5, "main", true);
    let main = checkout.git("git rev-parse main");
    let (branch, path) = checkout.open_pull("worktree").await.unwrap();
    let path = path.unwrap();
    assert_eq!(branch, "saint/pr-5/main");
    assert!(Path::new(&path).starts_with(&checkout.state.config.worktrees_dir));
    assert!(Path::new(&path).join("theirs.txt").exists());
    assert_eq!(checkout.git("git rev-parse main"), main);
    let upstream = sh(Path::new(&path), "git rev-parse --abbrev-ref '@{u}'");
    assert_eq!(upstream, "forker/main");
    // Asking again finds the same worktree.
    let again = checkout.open_pull("worktree").await.unwrap();
    assert_eq!(again, (branch.clone(), Some(path.clone())));

    // Work left on the branch survives, also when the fork is gone.
    sh(
        Path::new(&path),
        "echo mine > mine.txt; git add -A; git -c user.name=t -c user.email=t@example.invalid commit -qm mine",
    );
    checkout.git(&format!("git worktree remove '{path}'"));
    let (_, path) = checkout.open_pull("worktree").await.unwrap();
    let path = path.unwrap();
    assert!(Path::new(&path).join("mine.txt").exists());
    checkout.git(&format!(
        "git worktree remove '{path}'; git branch -D -q {branch}; git remote remove forker"
    ));
    std::fs::rename(
        checkout.root.0.join("head.git"),
        checkout.root.0.join("gone"),
    )
    .unwrap();
    checkout.git("git push -q ../origin.git main:refs/pull/5/head");
    let (_, path) = checkout.open_pull("worktree").await.unwrap();
    assert!(!Path::new(&path.unwrap()).join("theirs.txt").exists());
}

#[tokio::test]
async fn a_pull_request_never_overwrites_commits_that_exist_only_here() {
    let checkout = Checkout::new();
    checkout.install("gh", PULL_GH);
    checkout.git(
        "ln -s origin.git ../head.git; git remote set-url origin \"$(cd .. && pwd)/head.git\"
         git checkout -qb topic; echo a > b.txt; git add -A; git commit -qm a; git push -qu origin topic",
    );
    checkout.pull(5, "topic", false);
    let refused = checkout.open_pull("worktree").await.unwrap_err();
    assert!(refused.contains("already checked out in the main repo"));

    // The branch is behind GitHub: it moves on.
    checkout.git(
        "echo c > c.txt; git add -A; git commit -qm c; git push -q origin topic; git reset -q --hard HEAD~1; git checkout -q main",
    );
    let (branch, path) = checkout.open_pull("worktree").await.unwrap();
    let path = path.unwrap();
    assert_eq!(branch, "topic");
    assert!(Path::new(&path).join("c.txt").exists());
    let log = checkout.root.0.join("gh.log");
    // The repository has a remote already.
    assert_eq!(checkout.git("git remote"), "origin");

    // It went another way than GitHub: nothing is thrown away.
    checkout.git(&format!(
        "git worktree remove '{path}'; git checkout -q topic; git reset -q --hard HEAD~1
         echo d > d.txt; git add -A; git commit -qm d; git checkout -q main"
    ));
    let own = checkout.git("git rev-parse topic");
    let refused = checkout.open_pull("worktree").await.unwrap_err();
    assert!(refused.contains("commits that are not in this pull request"));
    assert_eq!(checkout.git("git rev-parse topic"), own);

    checkout.open_pull("local").await.unwrap();
    checkout.git("git checkout -q main; git branch -f topic origin/topic");
    let (branch, path) = checkout.open_pull("local").await.unwrap();
    assert_eq!((branch.as_str(), path), ("picked", None));
    let log = std::fs::read_to_string(&log).unwrap();
    let forced: Vec<bool> = log
        .lines()
        .filter(|line| line.starts_with("pr checkout 5"))
        .map(|line| line.ends_with("--force"))
        .collect();
    assert_eq!(forced, [false, true]);
}
