//! Runs git for a stacked action, reporting its hooks while they run.
use super::{Failure, Publisher};
use crate::rpc::{projects_and_git::no_window_cmd, Scratch};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};

const ERROR_LIMIT: usize = 64 * 1024;
const HOOK_POLL: Duration = Duration::from_millis(100);
const HOOK_LINE_CHARS: usize = 500;

#[derive(Clone)]
pub(super) struct Git<'a> {
    pub cwd: &'a str,
    /// The client's GitLab session, for remotes that need it.
    pub env: &'a HashMap<String, String>,
}

impl Git<'_> {
    fn command(&self, args: &[&str]) -> tokio::process::Command {
        let mut command = no_window_cmd("git");
        command
            .args(args)
            .current_dir(self.cwd)
            .envs(self.env)
            .env("LC_ALL", "C")
            // A selected `[id].tsx` is that file, not a pattern.
            .env("GIT_LITERAL_PATHSPECS", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    pub fn failure(&self, operation: &str, args: &[&str], detail: &str) -> Failure {
        let command = format!("git {}", args.join(" "));
        let operation = format!("GitCore.{operation}");
        Failure {
            message: format!(
                "Git command failed in {operation}: {command} ({}) - {detail}",
                self.cwd
            ),
            error: json!({
                "_tag": "GitCommandError", "command": command, "cwd": self.cwd,
                "detail": detail, "operation": operation,
            }),
        }
    }

    /// Output beyond `limit` bytes is read and dropped, so git never stalls on it.
    pub async fn read(
        &self,
        operation: &str,
        args: &[&str],
        limit: usize,
    ) -> Result<String, Failure> {
        let failed = |error: std::io::Error| self.failure(operation, args, &error.to_string());
        let mut child = self.command(args).spawn().map_err(failed)?;
        let (out, err) = (child.stdout.take(), child.stderr.take());
        let (out, err) = tokio::join!(bounded(out, limit), bounded(err, ERROR_LIMIT));
        if child.wait().await.map_err(failed)?.success() {
            return Ok(out);
        }
        let detail = match err.trim() {
            "" => out.trim(),
            detail => detail,
        };
        Err(self.failure(
            operation,
            args,
            if detail.is_empty() {
                "git failed"
            } else {
                detail
            },
        ))
    }

    pub async fn run(&self, operation: &str, args: &[&str]) -> Result<String, Failure> {
        self.read(operation, args, 1024 * 1024).await
    }

    /// `None` when git reports failure or says nothing.
    pub async fn ask(&self, args: &[&str]) -> Option<String> {
        let answer = self.run("ask", args).await.ok()?;
        Some(answer.trim().to_owned()).filter(|answer| !answer.is_empty())
    }

    pub async fn config(&self, key: &str) -> Option<String> {
        self.ask(&["config", "--get", key]).await
    }

    pub async fn commit_exists(&self, reference: &str) -> bool {
        let commit = format!("{reference}^{{commit}}");
        let args = [
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &commit,
        ];
        self.ask(&args).await.is_some()
    }

    /// Commits the index, passing on what git and the repository's hooks print.
    pub async fn commit(
        &self,
        subject: &str,
        body: &str,
        publisher: &Publisher,
    ) -> Result<String, Failure> {
        let mut args = vec!["commit", "-m", subject];
        if !body.is_empty() {
            args.extend(["-m", body]);
        }
        let failed =
            |error: std::io::Error| self.failure("commit.commit", &args, &error.to_string());
        let scratch = Scratch::create("git-trace").map_err(failed)?;
        let mut hooks = Hooks::new(scratch.0.join("trace.json"));
        let mut child = self
            .command(&args)
            .env("GIT_TRACE2_EVENT", &hooks.trace)
            .spawn()
            .map_err(failed)?;
        let mut out = child
            .stdout
            .take()
            .map(|pipe| BufReader::new(pipe).split(b'\n'));
        let mut err = child
            .stderr
            .take()
            .map(|pipe| BufReader::new(pipe).split(b'\n'));
        let mut detail = String::new();
        let mut poll = tokio::time::interval(HOOK_POLL);
        let mut end_waits = false;
        while out.is_some() || err.is_some() {
            let (stream, line) = tokio::select! {
                biased;
                // Git passes on what hooks print as errors, and prints its own summary after them.
                line = next_line(&mut err) => ("stderr", line),
                line = next_line(&mut out) => ("stdout", line),
                _ = poll.tick() => {
                    // A hook's last lines may arrive just after its end was written.
                    end_waits = hooks.publish(publisher, end_waits).await;
                    continue;
                }
            };
            let Some(line) = line else {
                if stream == "stdout" {
                    out = None
                } else {
                    err = None
                }
                continue;
            };
            // What a hook printed is reported before its end.
            hooks.publish(publisher, false).await;
            if detail.len() < ERROR_LIMIT {
                detail.push_str(&line);
                detail.push('\n');
            }
            let text: String = line.trim().chars().take(HOOK_LINE_CHARS).collect();
            if !text.is_empty() {
                let hook = hooks.running.last().map(|hook| hook.name.clone());
                let event = json!({"kind":"hook_output","hookName":hook,"stream":stream,"text":text.trim_end()});
                publisher.emit(event).await;
            }
        }
        let status = child.wait().await.map_err(failed)?;
        hooks.publish(publisher, true).await;
        if !status.success() {
            let detail = match detail.trim() {
                "" => "git commit failed",
                detail => detail,
            };
            return Err(self.failure("commit.commit", &args, detail));
        }
        let head = ["rev-parse", "HEAD"];
        Ok(self
            .run("commit.revParseHead", &head)
            .await?
            .trim()
            .to_owned())
    }
}

type Lines<T> = Option<tokio::io::Split<BufReader<T>>>;

async fn next_line<T: AsyncRead + Unpin>(lines: &mut Lines<T>) -> Option<String> {
    let Some(lines) = lines else {
        return std::future::pending().await;
    };
    let line = lines.next_segment().await.ok()??;
    Some(String::from_utf8_lossy(&line).into_owned())
}

async fn bounded(pipe: Option<impl AsyncRead + Unpin>, limit: usize) -> String {
    let Some(mut pipe) = pipe else {
        return String::new();
    };
    let mut kept = Vec::new();
    let _ = (&mut pipe).take(limit as u64).read_to_end(&mut kept).await;
    let _ = tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await;
    String::from_utf8_lossy(&kept).into_owned()
}

struct Hook {
    key: (String, String),
    name: String,
    started: Instant,
}

/// Follows the hooks in the trace git writes while it runs.
struct Hooks {
    trace: PathBuf,
    read: usize,
    unseen: VecDeque<Value>,
    running: Vec<Hook>,
}

impl Hooks {
    fn new(trace: PathBuf) -> Self {
        Self {
            trace,
            read: 0,
            unseen: VecDeque::new(),
            running: Vec::new(),
        }
    }

    fn unread(&mut self) -> Vec<Value> {
        let Some(added) = read_from(&self.trace, self.read) else {
            return Vec::new();
        };
        let Some(end) = added.iter().rposition(|byte| *byte == b'\n') else {
            return Vec::new();
        };
        self.read += end + 1;
        let lines = added[..end].split(|byte| *byte == b'\n');
        lines
            .filter_map(|line| serde_json::from_slice(line).ok())
            .collect()
    }

    /// Without `ends`, stops before the first end of a hook and says so.
    async fn publish(&mut self, publisher: &Publisher, ends: bool) -> bool {
        let unread = self.unread();
        self.unseen.extend(unread);
        while let Some(record) = self.unseen.pop_front() {
            if !ends && record["event"] == "child_exit" {
                self.unseen.push_front(record);
                return true;
            }
            // Git run by a hook writes to the same file and counts its children from 0 again.
            let key = (record["sid"].to_string(), record["child_id"].to_string());
            match record["event"].as_str() {
                Some("child_start") if record["child_class"] == "hook" => {
                    let name = record["hook_name"].as_str().unwrap_or_default().trim();
                    if name.is_empty() {
                        continue;
                    }
                    self.running.push(Hook {
                        key,
                        name: name.to_owned(),
                        started: Instant::now(),
                    });
                    publisher
                        .emit(json!({"kind":"hook_started","hookName":name}))
                        .await;
                }
                Some("child_exit") => {
                    let Some(at) = self.running.iter().position(|hook| hook.key == key) else {
                        continue;
                    };
                    let hook = self.running.remove(at);
                    let took =
                        u64::try_from(hook.started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let event = json!({
                        "kind":"hook_finished","hookName":hook.name,
                        "exitCode":record["code"].as_i64(),"durationMs":took,
                    });
                    publisher.emit(event).await;
                }
                _ => {}
            }
        }
        false
    }
}

fn read_from(path: &Path, offset: usize) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(offset as u64)).ok()?;
    let mut added = Vec::new();
    file.read_to_end(&mut added).ok()?;
    Some(added)
}
