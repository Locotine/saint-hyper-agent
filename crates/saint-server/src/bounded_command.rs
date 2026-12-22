//! Runs a program to its end with a limit: closed stdin, capped output, and no process left
//! behind when it is stopped early.

use std::future::Future;
use std::process::Stdio;

use crate::rpc::features::flow_gate::{kill_gate_tree, read_limited, KILL_DRAIN_GRACE};

pub(crate) struct Finished {
    /// `None` when it was stopped early or ended by a signal.
    pub code: Option<i32>,
    /// `until` came before the program's own end.
    pub stopped: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `command` until it ends or `until` does. Keeps `max_bytes` of each output.
pub(crate) async fn run(
    mut command: tokio::process::Command,
    until: impl Future<Output = ()>,
    max_bytes: usize,
) -> std::io::Result<Finished> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Its own process group, so a kill reaches every process the program started.
    #[cfg(unix)]
    command.process_group(0);
    let (mut child, tree) = saint_providers::process_tree::spawn(&mut command)?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let read = tokio::spawn(async move {
        let out = async {
            match stdout {
                Some(pipe) => read_limited(pipe, max_bytes).await,
                None => Vec::new(),
            }
        };
        let err = async {
            match stderr {
                Some(pipe) => read_limited(pipe, max_bytes).await,
                None => Vec::new(),
            }
        };
        tokio::join!(out, err)
    });
    let ended = tokio::select! {
        status = child.wait() => Some(status?),
        () = until => None,
    };
    if ended.is_none() {
        kill_gate_tree(&mut child, &tree);
        child.wait().await?;
    }
    // A process outside the tree could keep a pipe open; do not wait on it forever.
    let reader = read.abort_handle();
    let (out, err) = match tokio::time::timeout(KILL_DRAIN_GRACE, read).await {
        Ok(read) => read.unwrap_or_default(),
        Err(_) => {
            reader.abort();
            return Err(std::io::Error::other("Its output could not be read."));
        }
    };
    Ok(Finished {
        code: ended.and_then(|status| status.code()),
        stopped: ended.is_none(),
        stdout: String::from_utf8_lossy(&out).into_owned(),
        stderr: String::from_utf8_lossy(&err).into_owned(),
    })
}
