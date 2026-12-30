//! A new worktree for a thread, optionally with the uncommitted work of a checkout
//! (TypeScript `GitCore.createDetachedWorktree` and `copyCheckoutChanges`).
//!
//! The work either arrives whole or there is no worktree: a thread that starts without some of
//! the user's files, and does not say so, is worse than one that does not start.

use std::{collections::HashMap, path::Path};

pub(crate) struct NewWorktree<'a> {
    pub root: &'a Path,
    pub path: &'a Path,
    pub target_ref: &'a str,
    pub new_branch: Option<&'a str>,
    pub copy_changes_from: Option<&'a Path>,
    pub start_from_upstream: bool,
    pub env: &'a HashMap<String, String>,
}

fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    saint_git::run_git_with_env(cwd, args, None).map_err(|error| error.to_string())
}

fn commit_of(cwd: &Path, rev: &str) -> Result<String, String> {
    let rev = format!("{rev}^{{commit}}");
    let out = git(cwd, &["rev-parse", "--verify", "--end-of-options", &rev])?;
    Ok(out.trim().to_string())
}

/// How long a slow remote may hold up a new chat (TypeScript `WORKTREE_BASE_REFRESH_TIMEOUT`).
const FETCH_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Fetches `source` of `remote` into `target`. Without the network the worktree starts from what
/// is here.
fn fetch(root: &Path, remote: &str, source: &str, target: &str, env: &HashMap<String, String>) {
    let mut command = crate::rpc::projects_and_git::no_window_cmd("git");
    command
        .args(["fetch", "--quiet", "--no-tags", remote])
        .arg(format!("+{source}:{target}"))
        .current_dir(root)
        .envs(env)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0");
    let finished = tokio::runtime::Handle::current().block_on(crate::bounded_command::run(
        command,
        tokio::time::sleep(FETCH_LIMIT),
        64 * 1024,
    ));
    let problem = match finished {
        Ok(done) if done.stopped => "it took too long".to_string(),
        Ok(done) if done.code == Some(0) => return,
        Ok(done) => done.stderr.trim().to_string(),
        Err(error) => error.to_string(),
    };
    tracing::warn!(remote, source, problem, "Could not fetch the base of a new worktree");
}

/// Fetches a remote branch that has no local copy; the branch picker offers those too.
fn refresh_remote_ref(root: &Path, name: &str, env: &HashMap<String, String>) {
    let known = format!("refs/remotes/{name}");
    let is_local = commit_of(root, &format!("refs/heads/{name}")).is_ok();
    if is_local || commit_of(root, &known).is_err() {
        return;
    }
    let remotes = git(root, &["remote"]).unwrap_or_default();
    let found = remotes
        .lines()
        .filter_map(|remote| Some((remote, name.strip_prefix(remote)?.strip_prefix('/')?)))
        .max_by_key(|(remote, _)| remote.len());
    if let Some((remote, branch)) = found {
        fetch(root, remote, &format!("refs/heads/{branch}"), &known, env);
    }
}

/// The upstream of a local branch, when the branch has nothing its upstream lacks.
fn newer_upstream(root: &Path, branch: &str, env: &HashMap<String, String>) -> Option<String> {
    let head = format!("refs/heads/{branch}");
    let read = |format: &str| {
        let format = format!("--format={format}");
        let out = git(root, &["for-each-ref", "--count=1", &format, &head]).ok()?;
        Some(out.trim().to_string()).filter(|text| !text.is_empty())
    };
    let upstream = read("%(upstream)").filter(|name| name.starts_with("refs/remotes/"))?;
    let remote = read("%(upstream:remotename)")?;
    let source = read("%(upstream:remoteref)")?;
    fetch(root, &remote, &source, &upstream, env);
    read("%(upstream:track,nobracket)")
        .is_some_and(|track| track.starts_with("behind "))
        .then_some(upstream)
}

/// Creates the worktree and returns the commit it starts at. `on_copy` runs before the
/// uncommitted work is copied. Call it on a blocking thread of the runtime.
pub(crate) fn create(new: &NewWorktree, on_copy: impl FnOnce()) -> Result<String, String> {
    if new.start_from_upstream {
        refresh_remote_ref(new.root, new.target_ref, new.env);
    }
    let mut commit = commit_of(new.root, new.target_ref)?;
    if let Some(source) = new.copy_changes_from {
        if commit_of(source, "HEAD")? != commit {
            return Err("Cannot copy checkout changes because the selected ref is not that checkout's HEAD.".into());
        }
    }
    // Uncommitted edits were made on the local commit and may not apply to a newer one.
    let has_edits = match new.copy_changes_from {
        Some(source) => {
            let args = ["status", "--porcelain", "--untracked-files=all", "-z"];
            // A trailing slash marks a nested repository, which is never copied.
            git(source, &args)?
                .split('\0')
                .any(|entry| !entry.is_empty() && !entry.ends_with('/'))
        }
        None => false,
    };
    if new.start_from_upstream && !has_edits {
        if let Some(upstream) = newer_upstream(new.root, new.target_ref, new.env) {
            commit = commit_of(new.root, &upstream)?;
        }
    }
    if let Some(parent) = new.path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("Could not create {}: {error}", parent.display()))?;
    }
    let path = new.path.to_string_lossy();
    saint_git::git_create_detached_worktree(
        new.root,
        &path,
        &commit,
        new.new_branch,
        Some(new.env),
    )
    .map_err(|error| error.to_string())?;
    if let Some(source) = new.copy_changes_from {
        on_copy();
        if let Err(error) = copy_changes(source, new.path) {
            let removed = git(new.root, &["worktree", "remove", "--force", &path]);
            let branch = new.new_branch.filter(|name| !name.is_empty());
            if let (Ok(_), Some(branch)) = (removed, branch) {
                let _ = git(new.root, &["branch", "-D", branch]);
            }
            return Err(error);
        }
    }
    Ok(commit)
}

/// Copies edits of tracked files, untracked files and `.worktreeinclude` matches.
fn copy_changes(source: &Path, worktree: &Path) -> Result<(), String> {
    let patch = std::env::temp_dir().join(format!("saint-{}.patch", uuid::Uuid::new_v4()));
    let applied = apply_edits(source, worktree, &patch);
    let _ = std::fs::remove_file(&patch);
    applied?;
    // The project may be a subfolder of the repository, and the worktree is the whole of it.
    let prefix = git(source, &["rev-parse", "--show-prefix"])?;
    let prefix = prefix.trim_end_matches(['\r', '\n']);
    let mut paths = crate::worktree_ownership::transfer_paths(source)?;
    let top;
    let root = if prefix.is_empty() {
        source
    } else {
        top = git(source, &["rev-parse", "--show-toplevel"])?;
        let root = Path::new(top.trim_end_matches(['\r', '\n']));
        for path in &mut paths {
            path.insert_str(0, prefix);
        }
        paths.extend(crate::worktree_ownership::transfer_paths(root)?);
        paths.sort();
        paths.dedup();
        root
    };
    for relative in paths {
        let from = root.join(&relative);
        // The new worktree may itself be in an ignored folder of the checkout.
        if relative.ends_with('/') || from.starts_with(worktree) {
            continue;
        }
        copy_entry(&from, &worktree.join(&relative)).map_err(|error| {
            format!("Could not copy {relative} into the new worktree: {error}")
        })?;
    }
    Ok(())
}

fn apply_edits(source: &Path, worktree: &Path, patch: &Path) -> Result<(), String> {
    // Git writes the file itself: text in another encoding must not pass through a string.
    let output = format!("--output={}", patch.display());
    git(
        source,
        &[
            "diff",
            "--binary",
            "--full-index",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &output,
            "HEAD",
            "--",
        ],
    )?;
    let size = std::fs::metadata(patch).map(|file| file.len());
    if size.map_err(|error| format!("Could not read the uncommitted edits: {error}"))? == 0 {
        return Ok(());
    }
    let patch = patch.to_string_lossy();
    git(worktree, &["apply", "--whitespace=nowarn", &patch])
        .map(drop)
        .map_err(|error| format!("Could not copy the uncommitted edits: {error}"))
}

fn copy_entry(from: &Path, to: &Path) -> std::io::Result<()> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::symlink_metadata(to).is_ok() {
        return Err(std::io::ErrorKind::AlreadyExists.into());
    }
    let kind = std::fs::symlink_metadata(from)?.file_type();
    if !kind.is_symlink() {
        return std::fs::copy(from, to).map(drop);
    }
    let target = std::fs::read_link(from)?;
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, to);
    #[cfg(windows)]
    if from.is_dir() {
        std::os::windows::fs::symlink_dir(target, to)
    } else {
        std::os::windows::fs::symlink_file(target, to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::Scratch;

    struct Repos {
        root: Scratch,
    }

    impl Repos {
        /// `origin` and its clone `local`, both at one commit.
        fn new() -> Self {
            let root = Scratch::create("new-worktree-test").unwrap();
            let repos = Self { root };
            let origin = repos.dir("origin");
            std::fs::create_dir(&origin).unwrap();
            git(&origin, &["init", "-q", "-b", "main"]).unwrap();
            repos.identify(&origin);
            write(&origin, ".gitignore", ".env\nout/\n");
            write(&origin, ".worktreeinclude", ".env\n");
            write(&origin, "a.txt", "one\n");
            write(&origin, "gone.txt", "gone\n");
            write(&origin, "old.txt", "a file that gets another name\n");
            commit(&origin, "first");
            let clone = ["clone", "-q", "-c", "core.autocrlf=false", "origin", "local"];
            git(&repos.root.0, &clone).unwrap();
            repos.identify(&repos.dir("local"));
            repos
        }

        fn dir(&self, name: &str) -> std::path::PathBuf {
            self.root.0.join(name)
        }

        fn identify(&self, repo: &Path) {
            for (key, value) in [
                ("user.name", "t"),
                ("user.email", "t@example.invalid"),
                ("core.autocrlf", "false"),
            ] {
                git(repo, &["config", key, value]).unwrap();
            }
        }

        fn create(&self, from: &str, copy: bool, upstream: bool) -> Result<String, String> {
            let (local, path) = (self.dir("local"), self.dir("wt"));
            let new = NewWorktree {
                root: &local,
                path: &path,
                target_ref: from,
                new_branch: Some("saint/x"),
                copy_changes_from: copy.then_some(local.as_path()),
                start_from_upstream: upstream,
                env: &HashMap::new(),
            };
            create(&new, || {})
        }
    }

    fn write(dir: &Path, name: &str, text: impl AsRef<[u8]>) {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn commit(dir: &Path, message: &str) {
        git(dir, &["add", "-A"]).unwrap();
        git(dir, &["commit", "-qm", message]).unwrap();
    }

    #[tokio::test]
    async fn all_uncommitted_work_arrives() {
        tokio::task::spawn_blocking(everything_is_copied).await.unwrap();
    }

    fn everything_is_copied() {
        let repos = Repos::new();
        let local = repos.dir("local");
        write(&local, "a.txt", b"caf\xe9\n");
        std::fs::remove_file(local.join("gone.txt")).unwrap();
        git(&local, &["mv", "old.txt", "new.txt"]).unwrap();
        write(&local, "folder/deep/draft.txt", "draft\n");
        write(&local, ".env", "KEY=1\n");
        write(&local, "out/build.js", "ignored\n");
        repos.create("main", true, true).unwrap();
        let wt = repos.dir("wt");
        let read = |name: &str| std::fs::read(wt.join(name)).ok();
        assert_eq!(read("a.txt").unwrap(), b"caf\xe9\n");
        assert_eq!(read("folder/deep/draft.txt").unwrap(), b"draft\n");
        assert_eq!(read("new.txt").unwrap(), b"a file that gets another name\n");
        assert_eq!(read(".env").unwrap(), b"KEY=1\n");
        for name in ["gone.txt", "old.txt", "out/build.js"] {
            assert!(read(name).is_none(), "{name}");
        }
        // The checkout keeps its own work.
        assert_eq!(std::fs::read(local.join("a.txt")).unwrap(), b"caf\xe9\n");
    }

    #[test]
    fn work_around_a_project_in_a_subfolder_keeps_its_place() {
        let repos = Repos::new();
        let local = repos.dir("local");
        write(&local, "app/kept.txt", "kept\n");
        write(&local, "README.md", "root\n");
        commit(&local, "a project in a folder");
        write(&local, "app/README.md", "app\n");
        write(&local, "app/new.txt", "new\n");
        write(&local, "beside.txt", "beside\n");
        write(&local, ".env", "KEY=1\n");
        let (project, path) = (local.join("app"), repos.dir("wt"));
        let new = NewWorktree {
            root: &project,
            path: &path,
            target_ref: "main",
            new_branch: Some("saint/x"),
            copy_changes_from: Some(&project),
            start_from_upstream: false,
            env: &HashMap::new(),
        };
        create(&new, || {}).unwrap();
        for (name, text) in [
            ("README.md", "root\n"),
            ("app/README.md", "app\n"),
            ("app/new.txt", "new\n"),
            ("beside.txt", "beside\n"),
            (".env", "KEY=1\n"),
        ] {
            assert_eq!(
                std::fs::read_to_string(path.join(name)).unwrap(),
                text,
                "{name}"
            );
        }
        assert!(!path.join("new.txt").exists());
    }

    #[test]
    fn a_failed_copy_leaves_no_worktree() {
        let repos = Repos::new();
        let local = repos.dir("local");
        write(&local, "draft.txt", "draft\n");
        // The repository's own checkout hook puts another file in its place.
        let hook = repos.dir("hooks/post-checkout");
        write(&repos.root.0, "hooks/post-checkout", "#!/bin/sh\necho taken > draft.txt\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let hooks = hook.parent().unwrap().to_string_lossy().into_owned();
        git(&local, &["config", "core.hooksPath", &hooks]).unwrap();
        let error = repos.create("main", true, false).unwrap_err();
        assert!(error.contains("Could not copy draft.txt"), "{error}");
        assert!(!repos.dir("wt").exists());
        assert!(commit_of(&local, "saint/x").is_err());
    }

    #[tokio::test]
    async fn it_starts_from_the_upstream_only_when_that_loses_nothing() {
        tokio::task::spawn_blocking(upstream_rules).await.unwrap();
    }

    fn upstream_rules() {
        let repos = Repos::new();
        let (origin, local) = (repos.dir("origin"), repos.dir("local"));
        let clear = || {
            git(&local, &["worktree", "remove", "--force", "../wt"]).unwrap();
            git(&local, &["branch", "-D", "saint/x"]).unwrap();
        };
        write(&origin, "b.txt", "newer\n");
        commit(&origin, "second");
        assert_eq!(repos.create("main", false, true), commit_of(&origin, "HEAD"));
        clear();
        write(&origin, "b.txt", "newest\n");
        commit(&origin, "third");
        assert_eq!(repos.create("origin/main", false, true), commit_of(&origin, "HEAD"));
        clear();

        // A commit that was never pushed stays part of the new worktree.
        write(&local, "mine.txt", "mine\n");
        commit(&local, "not pushed");
        assert_eq!(repos.create("main", false, true), commit_of(&local, "HEAD"));
        assert!(repos.dir("wt").join("mine.txt").exists());
    }
}
