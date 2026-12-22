//! Adds a project from GitHub: clones next to the destination, checks the clone, moves it into
//! place and registers it (TypeScript `project/githubProjectProvisioning.ts`).
use super::{cli, cli::Call, cli::GhError, GitHub};
use crate::{
    path_lock::lock_path,
    pr_auto_fix::is_valid_github_repo_name_with_owner,
    rpc::{
        orchestration::{dispatch_command_scoped, normalize_display_path},
        projects_and_git::parse_github_remote,
    },
    rpc_ws::{encode_chunk, encode_exit_err, encode_exit_ok, RpcError},
    AppState,
};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::sync::{mpsc, Semaphore};

const CLONE_LIMIT: Duration = Duration::from_secs(30 * 60);
const CLONES_AT_ONCE: usize = 2;

fn refused(code: &str, message: &str) -> RpcError {
    RpcError::with_code(message, code)
}

fn retryable(code: &str, message: &str) -> RpcError {
    RpcError {
        retryable: true,
        ..refused(code, message)
    }
}

/// `owner/repository`, or its https address on github.com.
fn repository_of(input: &str) -> Option<String> {
    let input = input.trim();
    if is_valid_github_repo_name_with_owner(input) {
        return Some(input.to_owned());
    }
    let secure = input
        .get(..8)
        .is_some_and(|start| start.eq_ignore_ascii_case("https://"));
    let known = parse_github_remote(input).filter(|_| secure)?;
    known["nameWithOwner"].as_str().map(str::to_owned)
}

/// A folder name every system accepts (`normalizeProjectDirectoryName`).
fn folder_name(input: &str) -> Option<&str> {
    let name = input.trim();
    let stem = name.split('.').next().unwrap_or(name).to_ascii_lowercase();
    let numbered = |prefix: &str| {
        let number = stem.strip_prefix(prefix);
        number.is_some_and(|it| matches!(it.as_bytes(), [b'1'..=b'9']))
    };
    let reserved = matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
        || numbered("com")
        || numbered("lpt");
    let odd = |c: char| r#"<>:"/\|?*"#.contains(c) || c < ' ';
    let fits = !name.is_empty() && name.len() <= 255 && !name.ends_with('.');
    (fits && !reserved && !name.contains(odd)).then_some(name)
}

/// What the client is told about a failed clone. git's own words can hold paths and are not
/// repeated.
fn clone_failure(error: &GhError, staging: &str) -> RpcError {
    let said = error.detail.to_lowercase();
    let any = |phrases: &[&str]| phrases.iter().any(|phrase| said.contains(phrase));
    let limit = format!("{} timed out.", staging.to_lowercase());
    if any(&["-- --progress timed out.", &limit]) {
        return refused("CLONE_TIMEOUT", "The repository clone exceeded Saint's 30-minute limit. For very large repositories, clone it manually and add the local folder instead.");
    }
    if any(&[
        "repository not found",
        "could not resolve to a repository",
        "http 404",
    ]) {
        return refused(
            "REPOSITORY_NOT_FOUND",
            "The GitHub repository was not found, or the current account cannot access it.",
        );
    }
    if any(&[
        "authentication failed",
        "could not read username",
        "permission denied (publickey)",
        "not authenticated",
        "bad credentials",
        "http 401",
        "http 403",
        "returned error: 401",
        "returned error: 403",
        "401 unauthorized",
        "403 forbidden",
    ]) {
        return refused("AUTH_REQUIRED", "GitHub authentication is required. Sign in with `gh auth login` or configure Git credentials, then retry.");
    }
    if any(&[
        "could not resolve host",
        "failed to connect",
        "network is unreachable",
        "connection reset",
        "timed out",
    ]) {
        return retryable(
            "NETWORK_ERROR",
            "Saint could not reach GitHub. Check the server's network connection and retry.",
        );
    }
    if any(&["no space left on device", "disk full"]) {
        return refused(
            "DISK_FULL",
            "The repository could not be cloned because the destination disk is full.",
        );
    }
    if any(&["permission denied", "operation not permitted"]) {
        return refused(
            "PERMISSION_DENIED",
            "Saint does not have permission to write to the selected destination.",
        );
    }
    retryable("CLONE_FAILED", "The GitHub repository could not be cloned. Check the repository and Git configuration, then retry.")
}

fn move_failure(error: &std::io::Error) -> RpcError {
    match error.kind() {
        std::io::ErrorKind::AlreadyExists => refused("DESTINATION_CONFLICT", "The destination appeared while the repository was cloning. Choose another folder name or retry after removing it."),
        std::io::ErrorKind::PermissionDenied => refused("PERMISSION_DENIED", "Saint does not have permission to move the cloned repository into the selected destination."),
        _ => retryable("CLONE_FAILED", "The cloned repository could not be moved into the selected destination. Retry or choose another folder."),
    }
}

/// git's progress lines, one at a time and without what else a server may print.
#[derive(Default)]
struct Progress {
    rest: Vec<u8>,
    last: String,
}

impl Progress {
    fn read(&mut self, chunk: &[u8]) -> Vec<String> {
        static LINE: OnceLock<[regex::Regex; 2]> = OnceLock::new();
        let [line, escape] = LINE.get_or_init(|| {
            [
                r"(?i)^(remote:\s*)?(Enumerating objects|Counting objects|Compressing objects|Receiving objects|Resolving deltas|Updating files|Checking out files|Filtering content):",
                r"\x1b\[[0-?]*[ -/]*[@-~]",
            ]
            .map(|pattern| regex::Regex::new(pattern).expect("the pattern is valid"))
        });
        self.rest.extend_from_slice(chunk);
        let is_end = |byte: &u8| matches!(byte, b'\r' | b'\n');
        let end = self.rest.iter().rposition(is_end).map_or(0, |at| at + 1);
        let done: Vec<u8> = self.rest.drain(..end).collect();
        let excess = self.rest.len().saturating_sub(4096);
        self.rest.drain(..excess);
        let mut told = Vec::new();
        for part in done.split(is_end) {
            let part = String::from_utf8_lossy(part);
            let part: String = escape
                .replace_all(&part, "")
                .chars()
                .filter(|c| !c.is_control())
                .collect();
            let said: String = part.trim().chars().take(240).collect();
            if line.is_match(&said) && said != self.last {
                self.last.clone_from(&said);
                told.push(said);
            }
        }
        told
    }
}

/// Removes an unfinished clone, also when the client cancels.
struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        if self.0.exists() {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// Whether the folder is a clone of `repository`.
async fn is_clone_of(folder: &str, repository: &str) -> Result<bool, GhError> {
    let origin = cli::git(Call {
        cwd: folder,
        args: &["remote", "get-url", "origin"],
        allow_failure: true,
        limit: Some(Duration::from_secs(15)),
        ..Default::default()
    })
    .await?;
    if origin.ok {
        let found = parse_github_remote(&origin.stdout);
        let name = found.as_ref().and_then(|it| it["nameWithOwner"].as_str());
        return Ok(name.is_some_and(|name| name.eq_ignore_ascii_case(repository)));
    }
    let said = origin.stderr.trim().to_owned();
    let lower = said.to_lowercase();
    match lower.contains("not a git repository") || lower.contains("no such remote 'origin'") {
        true => Ok(false),
        false => Err(GhError::other("verify GitHub project clone", said)),
    }
}

struct Checkout {
    repository: String,
    root: PathBuf,
    created: bool,
}

/// The stream of one request.
struct Client {
    operation: String,
    request: String,
    out: mpsc::Sender<String>,
}

impl Client {
    async fn tell(&self, event: Value) {
        let _ = self.out.send(encode_chunk(&self.request, event)).await;
    }

    async fn phase(&self, phase: &str, message: &str) {
        self.tell(json!({
            "operationId": self.operation, "kind": "phase", "phase": phase, "message": message,
        }))
        .await;
    }
}

impl GitHub {
    async fn clone_into(
        &self,
        client: &Client,
        repository: &str,
        parent: &str,
        staging: &str,
    ) -> Result<(), GhError> {
        let signed_in = self
            .cli
            .run(Call {
                cwd: parent,
                args: &["api", "user", "--hostname", cli::HOST, "--jq", ".login"],
                ..Default::default()
            })
            .await
            .is_ok_and(|done| !done.stdout.trim().is_empty());
        let (seen, mut chunks) = mpsc::unbounded_channel();
        let mut call = Call {
            cwd: parent,
            truncate: true,
            limit: Some(CLONE_LIMIT),
            seen: Some(seen),
            // Nobody is there to answer a question.
            env: &[
                ("GCM_INTERACTIVE", "never"),
                ("GIT_TERMINAL_PROMPT", "0"),
                ("GIT_ASKPASS", ""),
                ("SSH_ASKPASS", ""),
                ("SSH_ASKPASS_REQUIRE", "never"),
            ],
            ..Default::default()
        };
        let url = format!("https://github.com/{repository}.git");
        let with_gh = [
            "repo",
            "clone",
            "--no-upstream",
            repository,
            staging,
            "--",
            "--progress",
        ];
        let with_git = ["clone", "--progress", "--", &url, staging];
        call.args = if signed_in { &with_gh } else { &with_git };
        let clone = async move {
            match signed_in {
                true => self.cli.run(call).await,
                false => cli::git(call).await,
            }
        };
        let tell = async {
            let mut progress = Progress::default();
            while let Some(chunk) = chunks.recv().await {
                for message in progress.read(&chunk) {
                    client
                        .tell(json!({
                            "operationId": client.operation, "kind": "clone-progress",
                            "phase": "cloning", "message": message,
                        }))
                        .await;
                }
            }
        };
        let (cloned, ()) = tokio::join!(Box::pin(clone), tell);
        cloned.map(drop)
    }

    async fn checkout(
        &self,
        state: &AppState,
        client: &Client,
        input: &Value,
    ) -> Result<(Checkout, Staging), RpcError> {
        static CLONES: Semaphore = Semaphore::const_new(CLONES_AT_ONCE);
        let text = |name: &str| input[name].as_str().unwrap_or_default().trim();
        client.phase("validating", "Validating repository").await;
        let repository = repository_of(text("repository")).ok_or_else(|| {
            refused(
                "INVALID_REPOSITORY",
                "Enter a GitHub repository as `owner/repository` or a GitHub.com repository URL.",
            )
        })?;
        let invalid = |message: &str| refused("INVALID_DESTINATION", message);
        let name = folder_name(text("directoryName")).ok_or_else(|| {
            invalid("Choose a valid folder name without path separators or reserved characters.")
        })?;
        let home = &state.config.home_dir;
        let parent = match text("destinationParent") {
            "~" => home.clone(),
            path => match path.strip_prefix("~/").or(path.strip_prefix("~\\")) {
                Some(rest) => home.join(rest),
                None => PathBuf::from(path),
            },
        };
        if !parent.is_absolute() {
            return Err(invalid(
                "Choose an absolute destination folder on the Saint server.",
            ));
        }
        if !parent.is_dir() {
            return Err(invalid(
                "The destination folder does not exist or is not a directory.",
            ));
        }
        let parent = parent
            .canonicalize()
            .map_err(|_| invalid("The destination folder could not be resolved."))?;
        let parent = normalize_display_path(&parent);
        let root = Path::new(&parent).join(name);

        let _alone = lock_path(root.clone()).await;
        let staging = format!(".saint-clone-{}", uuid::Uuid::new_v4().simple());
        let staging = Staging(Path::new(&parent).join(staging));
        if self::existing(&root, &repository).await? {
            let created = false;
            return Ok((
                Checkout {
                    repository,
                    root,
                    created,
                },
                staging,
            ));
        }
        client
            .phase("resolving-access", "Resolving GitHub access")
            .await;
        client
            .phase("cloning", &format!("Cloning {repository}"))
            .await;
        let path = staging.0.to_string_lossy().into_owned();
        {
            let _slot = CLONES.acquire().await;
            self.clone_into(client, &repository, &parent, &path)
                .await
                .map_err(|error| clone_failure(&error, &path))?;
        }
        client.phase("verifying", "Verifying checkout").await;
        let is_right = is_clone_of(&path, &repository)
            .await
            .map_err(|error| clone_failure(&error, &path))?;
        if !is_right {
            return Err(refused(
                "CLONE_FAILED",
                "The cloned repository's origin does not match the requested GitHub repository.",
            ));
        }
        let created = !self::existing(&root, &repository).await?;
        if created {
            std::fs::rename(&staging.0, &root).map_err(|error| move_failure(&error))?;
        }
        Ok((
            Checkout {
                repository,
                root,
                created,
            },
            staging,
        ))
    }
}

/// Whether the destination already is this repository. Anything else there is an error.
async fn existing(root: &Path, repository: &str) -> Result<bool, RpcError> {
    let conflict = |message: &str| Err(refused("DESTINATION_CONFLICT", message));
    if !root.exists() {
        return Ok(false);
    }
    if !root.is_dir() {
        return conflict(
            "The destination already exists and is not a directory. Choose another folder name.",
        );
    }
    let path = root.to_string_lossy();
    match is_clone_of(&path, repository).await {
        Ok(true) => Ok(true),
        Ok(false) => conflict("The destination already contains different files or a different repository. Choose another folder name."),
        Err(error) => Err(clone_failure(&error, &path)),
    }
}

/// The project of the checkout: the one that has this folder already, else a new one.
async fn register(
    state: &Arc<AppState>,
    input: &Value,
    root: &str,
    scope: Option<&str>,
) -> Result<String, RpcError> {
    let known = || {
        let db = state.db.as_ref()?.lock().ok()?;
        let known = db.find_project_by_workspace_root_for_owner(root, scope);
        known.ok().flatten()
    };
    if let Some(id) = known() {
        return Ok(id);
    }
    let title = Path::new(root).file_name().unwrap_or_default();
    let create = json!({
        "type": "project.create",
        "commandId": input["commandId"],
        "projectId": input["projectId"],
        "kind": "project",
        "title": title.to_string_lossy(),
        "workspaceRoot": root,
        "createWorkspaceRootIfMissing": false,
        "defaultModelSelection": input["defaultModelSelection"],
        "spaceId": input["newProjectSpaceId"],
        "createdAt": input["createdAt"],
    });
    match dispatch_command_scoped(state.clone(), create, scope).await {
        Ok(_) => Ok(input["projectId"].as_str().unwrap_or_default().to_owned()),
        // Someone else may have added it in the meantime.
        Err(error) => known().ok_or(error),
    }
}

/// Streams `projects.provisionFromGitHub`.
pub(crate) async fn provision(
    state: Arc<AppState>,
    input: Value,
    request: String,
    out: mpsc::Sender<String>,
    scope: Option<String>,
) {
    let client = Client {
        operation: input["operationId"].as_str().unwrap_or_default().to_owned(),
        request,
        out,
    };
    let required = [
        "operationId",
        "repository",
        "destinationParent",
        "directoryName",
        "commandId",
        "projectId",
    ];
    let missing = required.iter().find(|name| {
        input[**name]
            .as_str()
            .map_or(true, |it| it.trim().is_empty())
    });
    let checked = match missing {
        Some(name) => Err(refused(
            "INVALID_INPUT",
            &format!("Missing required field: {name}"),
        )),
        None => Box::pin(state.github.checkout(&state, &client, &input)).await,
    };
    let (checkout, staging) = match checked {
        Ok(done) => done,
        Err(error) => {
            let end = encode_exit_err(&client.request, &error);
            let _ = client.out.send(end).await;
            return;
        }
    };
    // A task of its own: a client that leaves now still gets a registered project.
    let finish = tokio::spawn(async move {
        client.phase("registering", "Adding project to Saint").await;
        let root = checkout.root.to_string_lossy().into_owned();
        let end = match register(&state, &input, &root, scope.as_deref()).await {
            Ok(project) => {
                client
                    .tell(json!({
                        "operationId": client.operation,
                        "kind": "completed",
                        "result": {
                            "operationId": client.operation,
                            "repository": checkout.repository,
                            "workspaceRoot": root,
                            "projectId": project,
                            "checkout": if checkout.created { "created" } else { "reused" },
                        },
                    }))
                    .await;
                encode_exit_ok(&client.request, Value::Null)
            }
            Err(error) => {
                if checkout.created {
                    // Kept, but out of the way, so the same request can be made again.
                    let kept = staging.0.with_extension("unregistered");
                    if let Err(error) = std::fs::rename(&checkout.root, &kept) {
                        tracing::warn!(%error, "Could not move an unregistered GitHub checkout");
                    }
                }
                encode_exit_err(&client.request, &error)
            }
        };
        let _ = client.out.send(end).await;
    });
    let _ = finish.await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_the_user_enters() {
        let of = |input: &str| repository_of(input);
        assert_eq!(of(" acme/widgets ").as_deref(), Some("acme/widgets"));
        assert_eq!(
            of("https://github.com/acme/widgets.git").as_deref(),
            Some("acme/widgets")
        );
        for wrong in ["git@github.com:acme/widgets", "https://gitlab.com/a/b", "a"] {
            assert_eq!(of(wrong), None, "{wrong}");
        }
        assert_eq!(folder_name(" widgets "), Some("widgets"));
        for wrong in ["", "..", "a/b", "a\\b", "con", "COM1.txt", "a.", "a?"] {
            assert_eq!(folder_name(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn tells_progress_once_and_nothing_else() {
        let mut progress = Progress::default();
        assert!(progress
            .read(b"Cloning into '/home/me/x'...\nReceiving obj")
            .is_empty());
        assert_eq!(
            progress.read(b"ects:  10% (1/10)\rReceiving objects:  10% (1/10)\r\x1b[Kremote: Counting objects: 3\n"),
            ["Receiving objects:  10% (1/10)", "remote: Counting objects: 3"]
        );
    }

    #[test]
    fn a_clone_failure_has_a_code_and_no_path() {
        let code = |detail: &str| {
            let error = clone_failure(&GhError::other("x", detail), "/p/.saint-clone-1");
            (error.code.unwrap(), error.retryable)
        };
        assert_eq!(
            code("git clone u /p/.saint-clone-1 timed out."),
            ("CLONE_TIMEOUT".into(), false)
        );
        assert_eq!(
            code("fatal: Connection timed out"),
            ("NETWORK_ERROR".into(), true)
        );
        assert_eq!(
            code("remote: Repository not found."),
            ("REPOSITORY_NOT_FOUND".into(), false)
        );
        assert_eq!(code("fatal: odd"), ("CLONE_FAILED".into(), true));
    }
}
