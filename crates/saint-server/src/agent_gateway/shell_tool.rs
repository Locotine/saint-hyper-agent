//! `saint_shell`: the command a full-access Claude session would otherwise run with its own Bash.
//! Here it can share a batch with file calls, so it costs no round of its own, and its long
//! output is shortened like that of any other command.
//!
//! Claude's Bash stays for what goes on in the background: Claude Code wakes the chat when such a
//! command ends, and lists and stops it.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::fast_file_tools::{read_int, require_workspace_cwd};
use super::tool_input::read_string;
use super::{browser_tools, claude_rules, GatewayCaller, ToolFailure};
use crate::AppState;

type ToolResult = Result<Value, ToolFailure>;

pub(super) const NAME: &str = "saint_shell";
pub(super) const DEFAULT_TIMEOUT_MS: i64 = 120_000;
/// Within `TOOL_CALL_LIMIT`, after which the caller stops waiting and learns nothing.
pub(super) const MAX_TIMEOUT_MS: i64 = 330_000;
const MAX_COMMAND_CHARS: usize = 64 * 1024;
/// A command that writes more than this is stopped before it fills the disk.
const MAX_OUTPUT_BYTES: u64 = 64 * 1024 * 1024;
/// Of a larger output only this much of its start and of its end is kept.
const KEPT_BYTES: u64 = 1024 * 1024;
const LOOK_AT_SIZE: Duration = Duration::from_millis(500);
const LOOK_AT_REST: Duration = Duration::from_secs(2);

/// Whether this chat runs its commands here. Claude's own Bash follows rules this tool cannot, so
/// a user who set any for it keeps it.
pub(crate) fn offered(state: &AppState, caller: &GatewayCaller) -> bool {
    if !caller.workspace_write || browser_tools::provider_of(state, caller).as_deref() != Some("claudeAgent") {
        return false;
    }
    let rules = claude_rules::of(state, &caller.thread_id);
    !rules.shell && shell(&rules.env).is_some()
}

struct Ran {
    output: String,
    code: Option<i32>,
    /// Why Saint stopped it, if it did.
    stopped: Option<String>,
}

/// Stops the command with everything it started unless it ended by itself, also when the call is
/// cancelled.
pub(super) struct Running {
    pub child: tokio::process::Child,
    pub tree: saint_providers::process_tree::ChildTree,
    pub ended: bool,
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.ended {
            crate::rpc::features::flow_gate::kill_gate_tree(&mut self.child, &self.tree);
        }
    }
}

/// The user's shell when it reads commands like Claude's Bash does.
#[cfg(not(windows))]
#[allow(clippy::unnecessary_wraps)]
fn shell(_env: &[(String, String)]) -> Option<PathBuf> {
    let own = std::env::var_os("SHELL").map(PathBuf::from);
    let fits = |path: &PathBuf| {
        let name = path.file_name().and_then(|name| name.to_str());
        matches!(name, Some("bash" | "zsh")) && path.is_file()
    };
    own.filter(fits)
        .or_else(|| saint_providers::generic_cli::resolve_binary_path("bash"))
        .or_else(|| Some(PathBuf::from("/bin/sh")))
}

/// Git Bash, where Claude Code looks for it. The `bash` on the path may be the one of WSL, which
/// is another computer with other files.
#[cfg(windows)]
fn shell(env: &[(String, String)]) -> Option<PathBuf> {
    const CHOSEN: &str = "CLAUDE_CODE_GIT_BASH_PATH";
    // It starts `usr/bin/bash.exe` with the programs of Git Bash on its path.
    let bash_of = |root: &Path| {
        let bash = root.join("bin/bash.exe");
        (bash.is_file() && root.join("usr/bin/bash.exe").is_file()).then_some(bash)
    };
    // From `cmd/git.exe`, `mingw64/bin/git.exe`, `bin/bash.exe` or `usr/bin/bash.exe`.
    let around = |program: PathBuf| program.ancestors().skip(2).take(2).find_map(bash_of);
    let chosen = env.iter().rev().find(|(name, _)| name == CHOSEN).map(|(_, path)| path.into());
    let chosen = chosen.or_else(|| std::env::var_os(CHOSEN)).map(PathBuf::from);
    if let Some(chosen) = chosen.filter(|path| path.is_file()) {
        return around(chosen);
    }
    let folder = |(name, below): &(&str, &str)| {
        let dir = PathBuf::from(std::env::var_os(name)?);
        bash_of(&dir.join(below))
    };
    saint_providers::generic_cli::resolve_binary_path("git").and_then(around).or_else(|| {
        [("ProgramFiles", "Git"), ("LOCALAPPDATA", "Programs/Git")].iter().find_map(folder)
    })
}

/// A path as Git Bash prints it (`/c/work`) the way Windows knows it (`C:/work`).
pub(super) fn windows_path(path: &str) -> Option<String> {
    let mut chars = path.strip_prefix('/')?.chars();
    let drive = chars.next().filter(|_| cfg!(windows)).filter(char::is_ascii_alphabetic)?;
    let rest = chars.as_str();
    (rest.is_empty() || rest.starts_with('/')).then(|| {
        format!("{}:/{}", drive.to_ascii_uppercase(), rest.trim_start_matches('/'))
    })
}

/// The command in a file. A Windows command line holds half as much as a command may have, and
/// Git Bash would take quotes and wildcards in it apart by rules of its own.
#[cfg(windows)]
struct Script(PathBuf);

#[cfg(windows)]
impl Script {
    /// Reads the file at once, so nothing the command leaves running needs it.
    const RUN: &str = r#"saint_command=$(<"$1"); shift; eval "$saint_command""#;

    fn new(command: &str) -> std::io::Result<Self> {
        let script = Self(std::env::temp_dir().join(format!("saint-shell-{}.sh", uuid::Uuid::new_v4())));
        std::fs::write(&script.0, command)?;
        Ok(script)
    }
}

#[cfg(windows)]
impl Drop for Script {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn execute(
    state: &AppState,
    thread_id: &str,
    command: &str,
    cwd: &Path,
    timeout: Duration,
) -> Result<Ran, ToolFailure> {
    let failed = |error: std::io::Error| ToolFailure::Text(format!("Failed to run the command: {error}"));
    // A file, not pipes: a server the command leaves running would hold a pipe open for good, and
    // both streams keep their order in it.
    let path = std::env::temp_dir().join(format!("saint-shell-{}", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(options.append(true), 0o600);
    // Git Bash writes nothing at all to a file it may only append to.
    #[cfg(windows)]
    options.write(true);
    let written = options.open(&path).map_err(failed)?;
    let output = std::fs::File::open(&path);
    // Only the open files need it.
    let _ = std::fs::remove_file(&path);
    let mut output = output.map_err(failed)?;
    let left = written.try_clone().map_err(failed)?;

    let rules = claude_rules::of(state, thread_id);
    let shell = shell(&rules.env).ok_or("Git Bash was not found. Use your own shell.")?;
    let mut cmd = crate::provider_runtime::build_spawn_command(&shell);
    let settings = crate::rpc::server_and_provider::load_settings(state);
    let thread = super::require_thread_shell(state, thread_id)?;
    let instance = thread["modelSelection"]["instanceId"].as_str().unwrap_or("claudeAgent");
    cmd.envs(crate::provider_accounts::environment(&state.config, &settings, instance));
    cmd.envs(rules.env);
    cmd.envs(state.gitlab_auth.child_env_for_scope(None).await);
    // What Claude Code sets for its Bash: programs look for the first, and nobody can answer an
    // editor.
    cmd.env("CLAUDECODE", "1").env("GIT_EDITOR", "true");
    #[cfg(not(windows))]
    cmd.arg("-c").arg(command);
    #[cfg(windows)]
    let script = Script::new(command).map_err(failed)?;
    #[cfg(windows)]
    cmd.args(["-c", Script::RUN, "bash"]).arg(&script.0);
    cmd.current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(written.try_clone().map_err(failed)?)
        .stderr(written)
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let (child, tree) = saint_providers::process_tree::spawn(&mut cmd).map_err(failed)?;
    drop(cmd);
    #[cfg(unix)]
    let group = child.id().and_then(|id| i32::try_from(id).ok());
    let mut running = Running { child, tree, ended: false };

    let deadline = tokio::time::Instant::now() + timeout;
    let mut look = tokio::time::interval(LOOK_AT_SIZE);
    let (status, stopped) = loop {
        tokio::select! {
            status = running.child.wait() => break (status.ok(), None),
            () = tokio::time::sleep_until(deadline) => {
                break (None, Some(format!("Stopped after {} s.", timeout.as_secs())));
            }
            _ = look.tick() => {
                if output.metadata().is_ok_and(|file| file.len() > MAX_OUTPUT_BYTES) {
                    break (None, Some("Stopped: it wrote more than 64 MB.".to_string()));
                }
            }
        }
    };
    // What a finished command left running goes on, like after Bash.
    running.ended = status.is_some();
    #[cfg(unix)]
    if let Some(group) = group.filter(|_| status.is_some()) {
        // SAFETY: signal 0 only asks whether the process group still has a member.
        keep_small(left, move || unsafe { libc::killpg(group, 0) } == 0);
    }
    // Its job ends with the last handle to it, and with the job everything in it.
    #[cfg(windows)]
    if running.ended && running.tree.has_members() {
        keep_small(left, move || running.tree.has_members());
    }
    let output = tokio::task::spawn_blocking(move || read_ends(&mut output)).await;
    Ok(Ran {
        output: output.map_err(|error| ToolFailure::Text(error.to_string()))?.map_err(failed)?,
        code: status.and_then(|status| status.code()),
        stopped,
    })
}

/// Empties the file whenever what a finished command left running has filled it: nobody reads it
/// any more, and it has no name by which the user could find it.
fn keep_small(mut file: std::fs::File, goes_on: impl Fn() -> bool + Send + 'static) {
    tokio::spawn(async move {
        while goes_on() {
            if file.metadata().is_ok_and(|file| file.len() > MAX_OUTPUT_BYTES) {
                // On Windows the command writes where this handle, a copy of its own, stands.
                let _ = file.set_len(0).and_then(|()| file.rewind());
            }
            tokio::time::sleep(LOOK_AT_REST).await;
        }
    });
}

fn read_ends(file: &mut std::fs::File) -> std::io::Result<String> {
    let size = file.metadata()?.len();
    let mut bytes = Vec::new();
    if size <= 2 * KEPT_BYTES {
        file.take(2 * KEPT_BYTES).read_to_end(&mut bytes)?;
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }
    file.take(KEPT_BYTES).read_to_end(&mut bytes)?;
    let start = String::from_utf8_lossy(&bytes).into_owned();
    bytes.clear();
    file.seek(SeekFrom::Start(size - KEPT_BYTES))?;
    file.take(KEPT_BYTES).read_to_end(&mut bytes)?;
    let left_out = size - 2 * KEPT_BYTES;
    Ok(format!("{start}\n[{left_out} bytes left out]\n{}", String::from_utf8_lossy(&bytes)))
}

fn directory(root: &str, cwd: Option<String>) -> Result<PathBuf, ToolFailure> {
    let cwd = cwd.map(|cwd| windows_path(&cwd).unwrap_or(cwd));
    let dir = Path::new(root).join(cwd.as_deref().unwrap_or_default());
    let found = crate::client_access::real_path(&dir).filter(|dir| dir.is_dir());
    found.ok_or_else(|| format!("Directory \"{}\" does not exist.", dir.display()).into())
}

/// `ok`, `exitCode` and `output`, as a batch reports it.
pub(super) async fn run(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    if !offered(state, caller) {
        return Err("saint_shell is not available in this session. Use your own shell.".into());
    }
    let command = read_string(args, "command", true)?.unwrap_or_default();
    if command.contains('\0') || command.chars().count() > MAX_COMMAND_CHARS {
        return Err(format!(
            "Argument \"command\" must not contain NUL bytes and must be <= {MAX_COMMAND_CHARS} chars."
        )
        .into());
    }
    let limits = (Some(1_000), Some(MAX_TIMEOUT_MS));
    let timeout = read_int(args, "timeoutMs", false, limits.0, limits.1)?;
    let timeout = Duration::from_millis(timeout.unwrap_or(DEFAULT_TIMEOUT_MS) as u64);
    let root = require_workspace_cwd(state, caller)?;
    let cwd = directory(&root, read_string(args, "cwd", false)?)?;

    let ran = execute(state, &caller.thread_id, &command, &cwd, timeout).await?;
    let full = ran.output.trim_end();
    let output = state.shell_outputs.for_model(state, &caller.thread_id, command.trim(), full);
    let mut result = json!({
        "ok": ran.code == Some(0),
        "exitCode": ran.code,
        "output": output,
    });
    if let Some(stopped) = ran.stopped {
        result["timedOut"] = json!(true);
        result["error"] = json!(format!("{stopped} For what takes longer, use Bash with run_in_background."));
    }
    Ok(result)
}

/// The result of a call of its own: the output as it is, which costs the model fewer tokens than
/// inside JSON.
pub(super) fn plain(outcome: ToolResult) -> Value {
    let result = match outcome {
        Ok(result) => result,
        Err(failure) => return super::tool_result_failure(&failure),
    };
    let output = result["output"].as_str().unwrap_or_default();
    let ok = result["ok"] == true;
    let head = match (&result["error"], result["exitCode"].as_i64()) {
        (Value::String(error), _) => Some(error.clone()),
        (_, Some(0)) => None,
        (_, Some(code)) => Some(format!("Exit code {code}")),
        _ => Some("Ended by a signal.".to_string()),
    };
    let parts: Vec<&str> = head.iter().map(String::as_str).chain([output]).collect();
    let text = parts.iter().filter(|part| !part.is_empty()).copied().collect::<Vec<_>>().join("\n");
    let text = if text.is_empty() { "(no output)".to_string() } else { text };
    let mut answer = json!({ "content": [{ "type": "text", "text": text }] });
    if !ok {
        answer["isError"] = json!(true);
    }
    answer
}

#[cfg(test)]
#[path = "shell_tool_tests.rs"]
mod tests;
