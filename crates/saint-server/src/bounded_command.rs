//! Runs a program to its end with a limit: a finite stdin, capped output, and no process left
//! behind when it is stopped early.

use std::future::Future;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;

use crate::rpc::features::flow_gate::{kill_gate_tree, read_watched, KILL_DRAIN_GRACE};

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
    command: tokio::process::Command,
    until: impl Future<Output = ()>,
    max_bytes: usize,
) -> std::io::Result<Finished> {
    run_watched(command, None, until, max_bytes, None).await
}

/// [`run`] with `input` as the program's whole stdin and its output handed to `seen` as it
/// comes.
pub(crate) async fn run_watched(
    mut command: tokio::process::Command,
    input: Option<&str>,
    until: impl Future<Output = ()>,
    max_bytes: usize,
    seen: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
) -> std::io::Result<Finished> {
    command
        .stdin(match input {
            Some(_) => Stdio::piped(),
            None => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Its own process group, so a kill reaches every process the program started.
    #[cfg(unix)]
    command.process_group(0);
    let (mut child, tree) = saint_providers::process_tree::spawn(&mut command)?;
    if let (Some(mut stdin), Some(input)) = (child.stdin.take(), input) {
        let input = input.to_owned();
        // A program that ends without reading it all closes the pipe; its exit says why.
        tokio::spawn(async move {
            let _ = stdin.write_all(input.as_bytes()).await;
        });
    }
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let read = tokio::spawn(async move {
        let out = async {
            match stdout {
                Some(pipe) => read_watched(pipe, max_bytes, seen.clone()).await,
                None => Vec::new(),
            }
        };
        let err = async {
            match stderr {
                Some(pipe) => read_watched(pipe, max_bytes, seen.clone()).await,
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
