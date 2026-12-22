//! The inbox and pull requests against a fake `gh` that answers from files and keeps a log.
use super::*;
use crate::rpc::{features::tests::test_state, Scratch};
use serde_json::json;
use std::{os::unix::fs::PermissionsExt, path::Path, process::Command};

/// `gh` that answers with the first `answers/<name>` whose name is found in its arguments,
/// where `/` is written `+`. `<name>.exit` fails it.
const GH: &str = r#"#!/bin/sh
root='@root@'
printf '%s\n' "$*" | tr '\n' ' ' >> "$root/log"; echo >> "$root/log"
case "$*" in *' -') cat > "$root/stdin";; esac
for file in "$root"/answers/*; do
  name=$(basename "$file" | tr '+' '/')
  case "$name" in *.exit) continue;; esac
  case "$*" in *"${name#*_}"*)
    cat "$file"
    [ -e "$file.exit" ] && { cat "$file.exit" >&2; exit 1; }
    exit 0;;
  esac
done
echo "unexpected: $*" >&2
exit 1
"#;

struct Fixture {
    root: Scratch,
    state: AppState,
}

fn sh(cwd: &Path, script: &str) -> String {
    let done = Command::new("sh")
        .args(["-ec", script])
        .current_dir(cwd)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&done.stderr).into_owned();
    assert!(done.status.success(), "{script}\n{said}");
    String::from_utf8_lossy(&done.stdout).trim().to_owned()
}

impl Fixture {
    /// Two projects of acme/widgets, one of them in a folder named after a branch.
    fn new() -> Self {
        let root = Scratch::create("github-test").unwrap();
        let gh = root.0.join("gh");
        let script = GH.replace("@root@", &root.0.to_string_lossy());
        std::fs::write(&gh, script).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
        sh(
            &root.0,
            "mkdir answers repo; cd repo; git init -q -b main
             git config user.name t; git config user.email t@example.invalid
             git remote add origin https://github.com/acme/widgets.git
             echo one > a; git add -A; git commit -qm one; git worktree add -q ../fix -b fix 2>/dev/null",
        );
        let mut state = (*test_state().0).clone();
        state.github = Arc::new(GitHub::with_program(gh));
        // Another test may fork while the script is still open for writing.
        std::thread::sleep(Duration::from_millis(50));
        let fixture = Self { root, state };
        fixture.add_project("p1", "Widgets", "repo");
        fixture.add_project("p2", "fix", "fix");
        fixture
    }

    fn add_project(&self, id: &str, title: &str, folder: &str) {
        let db = self.state.db.as_ref().unwrap().lock().unwrap();
        let root = self.root.0.join(folder);
        db.connection()
            .execute(
                "INSERT INTO projection_projects (project_id, kind, title, workspace_root, scripts_json, created_at, updated_at, is_pinned, additional_folders_json)
                 VALUES (?1, 'project', ?2, ?3, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 0, '[]')",
                [id, title, &root.to_string_lossy()],
            )
            .unwrap();
    }

    fn answer(&self, name: &str, answer: impl ToString) {
        let file = self.root.0.join("answers").join(name.replace('/', "+"));
        std::fs::write(file, answer.to_string()).unwrap();
    }

    fn calls(&self) -> Vec<String> {
        let log = std::fs::read_to_string(self.root.0.join("log")).unwrap_or_default();
        log.lines().map(str::to_owned).collect()
    }

    fn pin(&self, project: &str, number: i64) {
        let db = self.state.db.as_ref().unwrap().lock().unwrap();
        assert!(db
            .set_pull_request_pin(project, "acme/widgets", number, true)
            .unwrap());
    }

    async fn list(&self, more: Value) -> Value {
        let mut payload = json!({"state":"open"});
        payload
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        self.state.github.list(&self.state, &payload).await.unwrap()
    }

    fn payload(&self, number: i64) -> Value {
        json!({"projectId":"p1","repository":"Acme/Widgets","number":number})
    }

    fn inbox(&self) {
        let limit = json!({"cost":1,"remaining":4000,"resetAt":"2099-01-01T00:00:00Z"});
        self.answer("1_-i repos/", "HTTP/2.0 200 OK\r\nETag: \"one\"\r\n\r\n[]");
        self.answer(
            "2_includeReview",
            json!({"data":{"viewer":{"login":"me"},"rateLimit":limit,"repository":{
                "pullRequests":{"totalCount":60,"nodes":[pull(5, "fix")]},
                "issues":{"totalCount":1,"nodes":[issue(7)]}},
                "reviewRequested":{"issueCount":1,"nodes":[{"number":5}]}}}),
        );
        self.answer(
            "3_mineQuery",
            json!({"data":{"rateLimit":limit,"mine":{"issueCount":2,"nodes":[issue(7),issue(3)]}}}),
        );
    }
}

fn pull(number: i64, branch: &str) -> Value {
    json!({"__typename":"PullRequest","number":number,"title":"Fix","url":"https://github.com/acme/widgets/pull/5",
        "state":"OPEN","createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-05T00:00:00Z",
        "headRefName":branch,"baseRefName":"main","author":{"login":"you"},"comments":{"totalCount":2}})
}

fn issue(number: i64) -> Value {
    json!({"__typename":"Issue","number":number,"title":"Bug","url":"https://github.com/acme/widgets/issues/7",
        "state":"OPEN","createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-03T00:00:00Z","author":{"login":"me"}})
}

#[tokio::test]
async fn one_read_serves_every_project_until_something_changes() {
    let it = Fixture::new();
    it.inbox();
    it.answer(
        "4_item_9",
        json!({"data":{"repository":{"item_9":pull(9, "old"),"item_8":null}},
            "errors":[{"type":"NOT_FOUND","path":["repository","item_8"],"message":"gone"}]}),
    );
    it.pin("p1", 9);
    it.pin("p1", 8);
    let listed = it.list(json!({})).await;
    let row = |number: i64| {
        let items = listed["items"].as_array().unwrap().iter();
        items
            .clone()
            .find(|row| row["number"] == number)
            .unwrap()
            .clone()
    };
    assert_eq!(listed["viewer"], "me");
    assert_eq!(listed["errors"], json!([]));
    assert_eq!(listed["repositoryBatches"][0]["totalPullRequests"], 60);
    assert_eq!(
        listed["repositoryBatches"][0]["truncatedPullRequests"],
        true
    );
    assert_eq!(listed["rateLimit"]["remaining"], 4000);
    assert_eq!(listed["reviewRequestedCount"], 1);
    // The pinned one is first, although GitHub's list did not have it.
    assert_eq!(listed["items"][0]["number"], 9);
    assert_eq!(row(5)["projectId"], "p2", "opens in the branch's worktree");
    assert_eq!(row(5)["projectContexts"].as_array().unwrap().len(), 2);
    assert_eq!(row(5)["viewerReviewRequested"], true);
    assert_eq!(row(3)["viewerInvolvement"]["involved"], true);
    let pins = {
        let db = it.state.db.as_ref().unwrap().lock().unwrap();
        db.list_pull_request_pins().unwrap()
    };
    assert_eq!(pins.len(), 1, "GitHub said that #8 is gone");

    assert_eq!(it.calls().len(), 4);
    // Without #8 the pins to look up are others, once.
    it.list(json!({})).await;
    let calls = it.calls().len();
    assert_eq!(calls, 5);
    it.list(json!({})).await;
    it.list(json!({"forceRefresh":true})).await;
    assert_eq!(it.calls().len(), calls, "nothing is asked twice");

    it.answer("0_issue comment", "");
    let mut comment = it.payload(7);
    comment["body"] = "a private word".into();
    let posted = it.state.github.issue_comment(&it.state, &comment).await;
    assert_eq!(posted.unwrap()["repository"], "acme/widgets");
    let stdin = std::fs::read_to_string(it.root.0.join("stdin")).unwrap();
    assert_eq!(stdin, "a private word");
    assert!(!it.calls().iter().any(|call| call.contains("private")));
    it.list(json!({})).await;
    let reads = it.calls().split_off(calls + 1);
    assert_eq!(reads.len(), 4, "a change is read at once: {reads:?}");
}

#[tokio::test]
async fn a_failing_repository_keeps_its_rows_and_a_limited_one_says_so() {
    let it = Fixture::new();
    it.inbox();
    it.list(json!({})).await;
    it.answer("2_includeReview.exit", "gh: Something broke");
    let payload = it.payload(7);
    let target = it.state.github.target(&it.state, &payload, false).await;
    it.state.github.changed(&target.unwrap(), false);
    let listed = it.list(json!({})).await;
    assert_eq!(listed["items"].as_array().unwrap().len(), 3);
    assert_eq!(listed["errors"][0]["message"], "Something broke");
    assert_eq!(listed["errors"][0]["showingCachedData"], true);
    let calls = it.calls().len();
    it.list(json!({})).await;
    assert_eq!(it.calls().len(), calls, "it waits before the next try");

    it.answer("1_-i repos/.exit", "gh: API rate limit exceeded");
    it.answer("1_-i repos/", "HTTP/2.0 403 Forbidden\r\n\r\n");
    let closed = json!({"state":"closed"});
    let limited = it.state.github.list(&it.state, &closed).await.unwrap_err();
    let error = RpcError::from(limited);
    assert_eq!(error.tag.as_deref(), Some("PullRequestsUnavailableError"));
    assert!(error.extra_fields.unwrap()["retryAt"].is_string());
}

#[tokio::test]
async fn a_repository_of_another_project_is_refused_before_gh_runs() {
    let it = Fixture::new();
    for (key, value, message) in [
        (
            "repository",
            "other/repo",
            "GitHub repository does not belong to the selected project.",
        ),
        (
            "repository",
            "--flag/x",
            "Invalid GitHub repository identity.",
        ),
        ("projectId", "gone", "Project not found."),
    ] {
        let mut payload = it.payload(5);
        payload[key] = value.into();
        let refused = it.state.github.diff(&it.state, &payload).await;
        assert!(matches!(refused, Err(Failure::Other(said)) if said == message));
    }
    assert!(it.calls().is_empty());
}

#[tokio::test]
async fn a_detail_has_its_threads_stack_and_merge_methods() {
    let it = Fixture::new();
    it.answer(
        "1_pr view",
        json!({"number":5,"title":"Fix","url":"https://github.com/acme/widgets/pull/5","headRefName":"fix","baseRefName":"main",
            "createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-05T00:00:00Z","author":{"login":"you"},
            "comments":[{"id":"c1","body":"later","createdAt":"2026-01-04T00:00:00Z"}],
            "reviews":[{"id":"r1","state":"APPROVED","submittedAt":"2026-01-03T00:00:00Z","author":{"login":"rev"}}]}),
    );
    it.answer(
        "2_repo view",
        json!({"mergeCommitAllowed":false,"squashMergeAllowed":true,"rebaseMergeAllowed":false,"deleteBranchOnMerge":true}),
    );
    let thread = |id: &str, resolved: bool| {
        json!({"isResolved":resolved,"comments":{"nodes":[{"id":id,"body":"x","path":"a",
            "createdAt":"2026-01-02T00:00:00Z","author":{"login":"rev"}}]}})
    };
    it.answer(
        "3_reviewThreads",
        json!({"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[thread("t1", false),thread("t2", true)],
            "pageInfo":{"hasNextPage":false}}}}}}),
    );
    let entry = |position: i64, number: i64| {
        json!({"position":position,"pullRequest":{"number":number,"title":"T","url":"https://github.com/acme/widgets/pull/1",
            "headRefName":"h","baseRefName":"b","state":"OPEN"}})
    };
    let stack = |entries: Value| {
        json!({"data":{"repository":{"pullRequest":{"stackEntry":{"position":2},"stack":{"number":1,"size":2,"baseRefName":"main",
            "entries":{"totalCount":2,"nodes":entries,"pageInfo":{"hasNextPage":false}}}}}}})
    };
    it.answer("4_stackEntry", stack(json!([entry(2, 5), entry(1, 4)])));
    let github = &it.state.github;
    let detail = github.detail(&it.state, &it.payload(5)).await.unwrap();
    let ids = detail["comments"].as_array().unwrap().iter();
    assert_eq!(
        ids.map(|it| it["id"].as_str().unwrap()).collect::<Vec<_>>(),
        ["t1", "r1", "c1"]
    );
    assert_eq!(detail["mergeCapabilities"]["squash"], true);
    assert_eq!(detail["mergeCapabilities"]["merge"], false);
    assert_eq!(detail["stack"]["entries"][0]["number"], 4);
    assert_eq!(detail["reviewers"][0]["login"], "rev");

    let mut merge = it.payload(5);
    merge["action"] = "merge".into();
    let refused = github.action(&it.state, &merge).await.unwrap_err();
    assert!(matches!(refused, Failure::Other(said) if said.contains("does not allow the merge")));
    // Without the asynchronous API the merge falls back to the plain command.
    it.answer("0_merge-async", r#"{"message":"Not Found"}"#);
    it.answer("0_merge-async.exit", "gh: Not Found (HTTP 404)");
    it.answer("0_pr merge 5", "");
    merge["mergeMethod"] = "squash".into();
    let merged = github.action(&it.state, &merge).await.unwrap();
    assert_eq!(merged["mergeOutcome"], "merged");
    let last = it.calls().pop().unwrap();
    assert!(last.starts_with("pr merge 5 --repo github.com/acme/widgets --squash"));
    // An incomplete stack is not merged.
    it.answer("4_stackEntry", stack(json!([entry(2, 5)])));
    assert!(github.action(&it.state, &merge).await.is_err());
    std::fs::remove_file(it.root.0.join("answers/0_merge-async.exit")).unwrap();
    it.answer(
        "4_stackEntry",
        json!({"data":{"repository":{"pullRequest":{}}}}),
    );
    it.answer(
        "0_merge-async",
        json!({"status":"failed","details":{"message":"Not mergeable"}}),
    );
    let failed = github.action(&it.state, &merge).await.unwrap_err();
    assert!(matches!(failed, Failure::GitHub(error) if error.detail == "Not mergeable"));
}

#[tokio::test]
async fn a_diff_github_refuses_is_made_from_the_checkout() {
    let it = Fixture::new();
    let shas = sh(
        &it.root.0.join("fix"),
        "echo two > a; git commit -qam two; git rev-parse main fix",
    );
    let (base, head) = shas.split_once('\n').unwrap();
    it.answer("1_pr diff", "");
    it.answer(
        "1_pr diff.exit",
        "HTTP 406: Sorry, the diff exceeded the maximum number of files (300)",
    );
    it.answer("2_pulls/5", format!("main {base} {head}"));
    let github = &it.state.github;
    let diff = github.diff(&it.state, &it.payload(5)).await.unwrap();
    assert!(diff["patch"].as_str().unwrap().contains("+two"));
    assert_eq!(diff["truncated"], false);
}

/// Every message of one `projects.provisionFromGitHub`.
async fn provision(it: &Fixture, more: Value) -> Vec<Value> {
    let mut input = json!({"operationId":"op","repository":"acme/new","destinationParent":it.root.0,
        "directoryName":"new","commandId":"c1","projectId":"p3","newProjectSpaceId":null,
        "defaultModelSelection":{"provider":"codex","model":"gpt-5"},"createdAt":"2026-01-01T00:00:00Z"});
    input
        .as_object_mut()
        .unwrap()
        .extend(more.as_object().unwrap().clone());
    let (out, mut messages) = tokio::sync::mpsc::channel(256);
    super::provision(Arc::new(it.state.clone()), input, "1".into(), out, None).await;
    let mut got = Vec::new();
    while let Some(message) = messages.recv().await {
        got.push(serde_json::from_str(&message).unwrap());
    }
    got
}

#[tokio::test]
async fn a_github_project_is_cloned_checked_and_registered_once() {
    let it = Fixture::new();
    it.answer("0_api user", "me");
    // The fake `gh` makes the clone in the folder it is given.
    let gh = it.root.0.join("gh");
    let made = "#!/bin/sh\ncase \"$*\" in 'repo clone'*) git init -q \"$5\" && git -C \"$5\" remote add origin https://github.com/@name@.git; printf 'Receiving objects: 100%%\\n' >&2; exit;; esac\n";
    let script = GH.replace("@root@", &it.root.0.to_string_lossy());
    let install = |name: &str| {
        let body = script.replacen("#!/bin/sh\n", &made.replace("@name@", name), 1);
        std::fs::write(&gh, body).unwrap();
        std::thread::sleep(Duration::from_millis(50));
    };
    let left = || {
        let entries = std::fs::read_dir(&it.root.0).unwrap().flatten();
        let names = entries.map(|entry| entry.file_name().to_string_lossy().into_owned());
        names
            .filter(|name| name.starts_with(".saint-clone"))
            .count()
    };

    install("other/repo");
    let wrong = provision(&it, json!({})).await;
    assert!(wrong.last().unwrap().to_string().contains("CLONE_FAILED"));
    assert!(!it.root.0.join("new").exists());
    assert_eq!(left(), 0);

    install("acme/new");
    let made = provision(&it, json!({})).await;
    let text = serde_json::to_string(&made).unwrap();
    let order = [
        "validating",
        "resolving-access",
        "Cloning acme/new",
        "Receiving objects: 100%",
        "verifying",
        "registering",
        "completed",
    ];
    let at: Vec<usize> = order.iter().map(|it| text.find(it).unwrap()).collect();
    assert!(at.windows(2).all(|two| two[0] < two[1]), "{text}");
    assert!(text.contains(r#""checkout":"created""#) && text.contains(r#""projectId":"p3""#));
    assert_eq!(left(), 0);

    let again = provision(&it, json!({"commandId":"c2","projectId":"p4"})).await;
    let text = serde_json::to_string(&again).unwrap();
    assert!(
        text.contains(r#""checkout":"reused""#) && text.contains(r#""projectId":"p3""#),
        "{text}"
    );
    let taken = provision(&it, json!({"directoryName":"repo"})).await;
    assert!(taken
        .last()
        .unwrap()
        .to_string()
        .contains("DESTINATION_CONFLICT"));
}
