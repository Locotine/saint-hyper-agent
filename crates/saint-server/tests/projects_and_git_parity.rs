//! Behavior parity with the retired TypeScript server for `projects.searchLocalEntries`,
//! `filesystem.browse`, `git.readFileAtRev`, `git.listBranches` and `git.status`.

use std::{
    path::{Path, PathBuf},
    process::Command as StdCommand,
    sync::Arc,
};

use saint_server::{rpc::projects_and_git, AppState};
use serde_json::{json, Value};
use uuid::Uuid;

fn temp_workspace(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("saint-{label}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create temp workspace");
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = StdCommand::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_repo(dir: &Path) {
    git(dir, &["init", "-b", "main"]);
    std::fs::write(dir.join("README.md"), "# parity\n").unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "base"]);
}

async fn call(state: &Arc<AppState>, method: &str, payload: Value) -> Value {
    projects_and_git::handle(state.clone(), method, payload)
        .await
        .unwrap_or_else(|err| panic!("{method} failed: {err:?}"))
}

fn str_list<'a>(entries: &'a Value, key: &str) -> Vec<&'a str> {
    entries
        .as_array()
        .expect("entries array")
        .iter()
        .filter_map(|e| e[key].as_str())
        .collect()
}

#[tokio::test]
async fn search_local_entries_returns_absolute_paths_ranked_by_name() {
    let root = temp_workspace("local-search");
    std::fs::write(root.join("README.md"), "x").unwrap();
    std::fs::create_dir_all(root.join("docs")).unwrap();
    std::fs::write(root.join("docs").join("readme.md.bak"), "x").unwrap();
    std::fs::write(root.join("docs").join("old-readme.md"), "x").unwrap();
    std::fs::create_dir_all(root.join(".hidden")).unwrap();
    std::fs::write(root.join(".hidden").join("readme"), "x").unwrap();
    std::fs::create_dir_all(root.join("node_modules")).unwrap();
    std::fs::write(root.join("node_modules").join("readme"), "x").unwrap();
    let state = Arc::new(AppState::new(None));
    let root_str = root.to_string_lossy().to_string();

    let res = call(
        &state,
        "projects.searchLocalEntries",
        json!({ "rootPath": root_str, "query": "@README.md", "limit": 10 }),
    )
    .await;
    let entries = &res["entries"];
    let readme = root.join("README.md").to_string_lossy().to_string();
    let bak = root
        .join("docs")
        .join("readme.md.bak")
        .to_string_lossy()
        .to_string();
    let old = root
        .join("docs")
        .join("old-readme.md")
        .to_string_lossy()
        .to_string();
    // Ranked by name: exact, then prefix, then substring, regardless of depth. Hidden and
    // ignored folders are skipped.
    assert_eq!(
        str_list(entries, "path"),
        vec![readme.as_str(), bak.as_str(), old.as_str()]
    );
    assert_eq!(entries[0]["name"], "README.md");
    assert_eq!(entries[0]["kind"], "file");
    assert_eq!(entries[0]["parentPath"].as_str(), Some(root_str.as_str()));
    let docs = root.join("docs").to_string_lossy().to_string();
    assert_eq!(entries[1]["parentPath"].as_str(), Some(docs.as_str()));
    assert_eq!(res["truncated"], false);

    // A leading `.` opts into dotfiles.
    let dot = call(
        &state,
        "projects.searchLocalEntries",
        json!({ "rootPath": root_str, "query": ".hid" }),
    )
    .await;
    let hidden = root.join(".hidden").to_string_lossy().to_string();
    assert_eq!(str_list(&dot["entries"], "path"), vec![hidden.as_str()]);
    assert_eq!(dot["entries"][0]["kind"], "directory");

    // Directories only.
    let dirs = call(
        &state,
        "projects.searchLocalEntries",
        json!({ "rootPath": root_str, "query": "doc", "includeFiles": false }),
    )
    .await;
    assert_eq!(str_list(&dirs["entries"], "path"), vec![docs.as_str()]);

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn filesystem_browse_completes_last_segment_like_ts_server() {
    let root = temp_workspace("browse");
    std::fs::create_dir_all(root.join("project").join(".git")).unwrap();
    std::fs::create_dir_all(root.join("projector")).unwrap();
    std::fs::create_dir_all(root.join("other")).unwrap();
    std::fs::create_dir_all(root.join(".dot")).unwrap();
    std::fs::write(root.join("project-file.txt"), "x").unwrap();
    let state = Arc::new(AppState::new(None));
    let root_str = root.to_string_lossy().to_string();
    let project = root.join("project").to_string_lossy().to_string();

    // Without a trailing separator the last segment is a prefix inside its parent.
    let res = call(
        &state,
        "filesystem.browse",
        json!({ "partialPath": project }),
    )
    .await;
    assert_eq!(res["parentPath"].as_str(), Some(root_str.as_str()));
    assert_eq!(
        str_list(&res["entries"], "name"),
        vec!["project", "projector"]
    );
    assert_eq!(
        res["entries"][0]["fullPath"].as_str(),
        Some(project.as_str())
    );
    assert_eq!(res["entries"][0]["isGitRepository"], true);
    assert_eq!(res["entries"][1]["isGitRepository"], false);

    // A trailing separator lists the folder itself, hidden folders included.
    let listed = call(
        &state,
        "filesystem.browse",
        json!({ "partialPath": format!("{root_str}{}", std::path::MAIN_SEPARATOR) }),
    )
    .await;
    assert_eq!(listed["parentPath"].as_str(), Some(root_str.as_str()));
    assert_eq!(
        str_list(&listed["entries"], "name"),
        vec![".dot", "other", "project", "projector"]
    );

    // Hidden folders appear without a trailing separator only for a `.` prefix.
    let partial = call(
        &state,
        "filesystem.browse",
        json!({ "partialPath": root.join("o").to_string_lossy() }),
    )
    .await;
    assert_eq!(str_list(&partial["entries"], "name"), vec!["other"]);
    let dotted = call(
        &state,
        "filesystem.browse",
        json!({ "partialPath": root.join(".d").to_string_lossy() }),
    )
    .await;
    assert_eq!(str_list(&dotted["entries"], "name"), vec![".dot"]);

    // Explicit relative paths resolve against the project cwd and fold `..`.
    let relative = call(
        &state,
        "filesystem.browse",
        json!({ "partialPath": "../oth", "cwd": project }),
    )
    .await;
    assert_eq!(relative["parentPath"].as_str(), Some(root_str.as_str()));
    assert_eq!(str_list(&relative["entries"], "name"), vec!["other"]);
    let no_cwd = projects_and_git::handle(
        state.clone(),
        "filesystem.browse",
        json!({ "partialPath": "./x" }),
    )
    .await;
    assert!(no_cwd.is_err(), "relative browse without cwd must fail");

    let missing = projects_and_git::handle(
        state.clone(),
        "filesystem.browse",
        json!({ "partialPath": format!("{}{}", root.join("nope").to_string_lossy(), std::path::MAIN_SEPARATOR) }),
    )
    .await;
    assert!(missing.is_err(), "browsing a missing folder must fail");

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn git_read_file_at_rev_resolves_commit_sha() {
    let dir = temp_workspace("rev-sha");
    init_repo(&dir);
    let head = git(&dir, &["rev-parse", "HEAD"]);
    std::fs::write(dir.join("README.md"), "# staged\n").unwrap();
    git(&dir, &["add", "README.md"]);
    let state = Arc::new(AppState::new(None));
    let cwd = dir.to_string_lossy().to_string();

    let at_head = call(
        &state,
        "git.readFileAtRev",
        json!({ "cwd": cwd, "filePath": "README.md", "rev": "HEAD" }),
    )
    .await;
    assert_eq!(at_head["resolvedRev"].as_str(), Some(head.as_str()));
    assert_eq!(at_head["contents"], "# parity\n");
    assert_eq!(at_head["missing"], false);

    let index = call(
        &state,
        "git.readFileAtRev",
        json!({ "cwd": cwd, "filePath": "README.md", "base": "index" }),
    )
    .await;
    assert_eq!(index["resolvedRev"], "index");
    assert_eq!(index["contents"], "# staged\n");

    let missing = call(
        &state,
        "git.readFileAtRev",
        json!({ "cwd": cwd, "filePath": "nope.md", "rev": "HEAD" }),
    )
    .await;
    assert_eq!(missing["missing"], true);
    assert_eq!(missing["resolvedRev"].as_str(), Some(head.as_str()));

    let bad_rev = projects_and_git::handle(
        state.clone(),
        "git.readFileAtRev",
        json!({ "cwd": cwd, "filePath": "README.md", "rev": "no-such-branch" }),
    )
    .await;
    assert!(
        bad_rev.is_err(),
        "an unresolvable revision is an error, not missing"
    );
    let escape = projects_and_git::handle(
        state.clone(),
        "git.readFileAtRev",
        json!({ "cwd": cwd, "filePath": "../outside.md", "rev": "HEAD" }),
    )
    .await;
    assert!(escape.is_err(), "paths outside the workspace are rejected");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn git_list_branches_default_comes_from_origin_head_only() {
    let dir = temp_workspace("branches");
    init_repo(&dir);
    git(&dir, &["branch", "feature"]);
    let state = Arc::new(AppState::new(None));
    let cwd = dir.to_string_lossy().to_string();

    let res = call(&state, "git.listBranches", json!({ "cwd": cwd })).await;
    let branches = res["branches"].as_array().expect("branches");
    assert_eq!(str_list(&res["branches"], "name"), vec!["main", "feature"]);
    for b in branches {
        assert_eq!(b["isRemote"], false);
        assert_eq!(
            b["isDefault"], false,
            "no origin/HEAD means no default: {b}"
        );
    }
    assert_eq!(res["hasOriginRemote"], false);

    // Record an origin whose HEAD points at `feature`, with a tracking ref per branch.
    git(
        &dir,
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/repo.git",
        ],
    );
    let head = git(&dir, &["rev-parse", "HEAD"]);
    git(&dir, &["update-ref", "refs/remotes/origin/main", &head]);
    git(&dir, &["update-ref", "refs/remotes/origin/feature", &head]);
    git(
        &dir,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/feature",
        ],
    );

    let res = call(&state, "git.listBranches", json!({ "cwd": cwd })).await;
    let branches = res["branches"].as_array().expect("branches");
    let names = str_list(&res["branches"], "name");
    assert_eq!(
        names,
        vec!["main", "feature", "origin/feature", "origin/main"]
    );
    assert_eq!(branches[0]["current"], true);
    assert_eq!(branches[0]["isDefault"], false);
    assert_eq!(branches[1]["isDefault"], true);
    for remote in &branches[2..] {
        assert_eq!(remote["isRemote"], true);
        assert_eq!(remote["isDefault"], false);
        assert_eq!(remote["remoteName"], "origin");
        assert!(remote["worktreePath"].is_null());
    }
    assert_eq!(res["hasOriginRemote"], true);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn git_status_reports_configured_pr_base_branch() {
    let dir = temp_workspace("pr-base");
    init_repo(&dir);
    let state = Arc::new(AppState::new(None));
    let cwd = dir.to_string_lossy().to_string();

    let status = call(&state, "git.status", json!({ "cwd": cwd })).await;
    assert!(status.get("configuredPrBaseBranch").is_some());
    assert!(status["configuredPrBaseBranch"].is_null());

    git(&dir, &["config", "branch.main.gh-merge-base", "develop"]);
    let status = call(&state, "git.status", json!({ "cwd": cwd })).await;
    assert_eq!(status["configuredPrBaseBranch"], "develop");

    let not_repo = temp_workspace("pr-base-none");
    let status = call(
        &state,
        "git.status",
        json!({ "cwd": not_repo.to_string_lossy() }),
    )
    .await;
    assert!(status["configuredPrBaseBranch"].is_null());

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&not_repo);
}

#[cfg(unix)]
#[tokio::test]
async fn an_action_on_a_link_leaves_what_it_points_to() {
    use std::os::unix::fs::symlink;
    let dir = temp_workspace("links");
    let outside = temp_workspace("links-outside");
    std::fs::write(dir.join("AGENTS.md"), "kept").unwrap();
    std::fs::create_dir_all(dir.join("packages/ui")).unwrap();
    std::fs::write(dir.join("packages/ui/index.ts"), "kept").unwrap();
    symlink("AGENTS.md", dir.join("CLAUDE.md")).unwrap();
    symlink("packages/ui", dir.join("ui")).unwrap();
    symlink(&outside, dir.join("out")).unwrap();
    let state = Arc::new(AppState::with_db(None, None));
    let act = |method: &'static str, mut payload: Value| {
        payload["cwd"] = json!(dir);
        projects_and_git::handle(state.clone(), method, payload)
    };
    let renamed = json!({ "relativePath": "CLAUDE.md", "newName": "NOTES.md" });
    act("projects.renameEntry", renamed).await.unwrap();
    let moved = json!({ "relativePath": "NOTES.md", "destinationDirectory": "packages" });
    act("projects.moveEntry", moved).await.unwrap();
    for link in ["packages/NOTES.md", "ui", "out"] {
        let deleted = act("projects.deleteEntry", json!({ "relativePath": link })).await;
        assert_eq!(deleted.unwrap()["kind"], "file", "{link}");
        assert!(std::fs::symlink_metadata(dir.join(link)).is_err(), "{link}");
    }
    assert_eq!(std::fs::read_to_string(dir.join("AGENTS.md")).unwrap(), "kept");
    assert!(dir.join("packages/ui/index.ts").is_file());
    assert!(outside.is_dir());
    for refused in [".", "..", "../x", "packages/.."] {
        let result = act("projects.deleteEntry", json!({ "relativePath": refused })).await;
        assert!(result.is_err(), "{refused}");
    }
    let taken = json!({ "relativePath": "AGENTS.md", "newName": "packages" });
    assert!(act("projects.renameEntry", taken).await.is_err());
    let recased = json!({ "relativePath": "AGENTS.md", "newName": "agents.md" });
    act("projects.renameEntry", recased).await.unwrap();
    assert!(dir.join("agents.md").is_file());
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(outside);
}

#[tokio::test]
async fn listed_entries_tell_what_git_ignores() {
    let root = temp_workspace("list-ignored");
    init_repo(&root);
    for folder in ["dist/deep", "src/out", "src/lib"] {
        std::fs::create_dir_all(root.join(folder)).unwrap();
    }
    std::fs::write(root.join(".gitignore"), "dist/\n*.log\n").unwrap();
    std::fs::write(root.join("src/.gitignore"), "/out\n").unwrap();
    for file in ["a.log", "kept.log", "dist/x.js", ":(top)odd"] {
        // Windows has no colon in names.
        let _ = std::fs::write(root.join(file), "x");
    }
    git(&root, &["add", "-f", "kept.log"]);
    let state = Arc::new(AppState::new(None));
    let ignored = async |cwd: &Path, below: Option<&str>, mark: bool| {
        let mut input = json!({ "cwd": cwd, "includeFiles": true, "includeHidden": true, "markIgnored": mark });
        if let Some(below) = below {
            input["relativePath"] = json!(below);
        }
        let listed = call(&state, "projects.listDirectories", input).await;
        let entries = listed["entries"].as_array().unwrap().clone();
        assert!(!entries.is_empty());
        let inside = below.map_or_else(String::new, |below| format!("{below}/"));
        for entry in &entries {
            let name = entry["name"].as_str().unwrap();
            assert_eq!(entry["path"], format!("{inside}{name}"));
        }
        let marked = entries.iter().filter(|entry| entry["ignored"] == true);
        marked.map(|entry| entry["path"].as_str().unwrap().to_string()).collect::<Vec<_>>()
    };

    // A file that Git tracks is not ignored, whatever the pattern says.
    assert_eq!(ignored(&root, None, true).await, ["dist", "a.log"]);
    assert_eq!(ignored(&root, Some("src"), true).await, ["src/out"]);
    assert_eq!(ignored(&root, Some("dist"), true).await, ["dist/deep", "dist/x.js"]);
    // Only for a listing that asks, and nothing outside a repository.
    assert!(ignored(&root, None, false).await.is_empty());
    let plain = temp_workspace("list-plain");
    std::fs::write(plain.join(".gitignore"), "*.log\n").unwrap();
    std::fs::write(plain.join("a.log"), "x").unwrap();
    assert!(ignored(&plain, None, true).await.is_empty());

    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(plain);
}
