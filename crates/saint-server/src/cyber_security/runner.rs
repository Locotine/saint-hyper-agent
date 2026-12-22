//! Runs one scanner against a project folder (TypeScript `cyberSecurity/scanners/runScanner.ts`):
//! finds or fetches its executable, starts it read-only inside the OS sandbox when the platform
//! has one, and turns its report into findings. Without an OS sandbox it still runs, held only by
//! the application's own limits, and its summary says so.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use saint_providers::generic_cli::resolve_binary_path;

use super::egress::Egress;
use super::findings::{clip, Finding};
use super::install::{self, Download, Failure, Pins};
use super::inventory::{read_start, Inventory};
use super::parsers::keep_worst;
use super::registry::{Context, LocalTarget, Scanner};
use super::sandbox::{self, Kind};
use crate::rpc::features::flow_gate::{kill_gate_tree, read_limited, KILL_DRAIN_GRACE};

const MAX_REPORT_BYTES: usize = 32 * 1024 * 1024;
const OFFLINE_TIMEOUT: Duration = Duration::from_secs(3 * 60);
const ONLINE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const DYNAMIC_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Added to every summary of a run without an OS sandbox: the project is not mounted read-only
/// and the network is not blocked there, so the person must be told.
const UNSANDBOXED_NOTE: &str =
    "ran without an OS sandbox: read-only project and network limits are advisory";
const NO_BWRAP_ATTENTION: &str = "bubblewrap (bwrap) is not installed on this machine, so scanners run without an OS sandbox. To confine them, install it, for example `sudo apt install bubblewrap` (needs administrator rights).";
const BWRAP_BLOCKED_ATTENTION: &str = "bubblewrap could not create a sandbox on this machine (it needs unprivileged user namespaces, which an administrator may have to allow). The scanner was not run unconfined.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Status {
    Done,
    /// It ran and broke.
    Failed,
    /// It did not run.
    Unavailable,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct Outcome {
    pub status: Status,
    pub summary: String,
    pub findings: Vec<Finding>,
    /// What the person must do before it can run or be confined.
    pub attention: Option<String>,
}

impl Outcome {
    fn new(status: Status, summary: impl Into<String>) -> Self {
        Self {
            status,
            summary: summary.into(),
            findings: Vec::new(),
            attention: None,
        }
    }

    pub fn unavailable(summary: impl Into<String>) -> Self {
        Self::new(Status::Unavailable, summary)
    }

    pub fn failed(summary: impl AsRef<str>) -> Self {
        Self::new(Status::Failed, clip(summary.as_ref(), 200))
    }
}

/// What every scanner of this server shares.
pub(super) struct Host {
    pub home: PathBuf,
    /// Saint's own data folder, which no scanner may read.
    pub saint_home: PathBuf,
    /// Where scanners fetched on first use live.
    pub tools: PathBuf,
    /// Outlives a run: each scanner keeps its own caches in a private subfolder used as its home.
    pub caches: PathBuf,
    pub sandbox: Option<Kind>,
    pub pins: Pins,
    pub download: Download,
}

pub(super) struct Job<'a> {
    pub root: &'a Path,
    pub inventory: &'a Inventory,
    /// The folder of this assessment; each scanner writes only into its own subfolder.
    pub scratch: &'a Path,
    /// Dynamic scanners only: the app and the templates folder.
    pub dynamic: Option<(&'a LocalTarget, &'a Path)>,
}

/// A scanner folder prepared by the host, such as a remote install that ships them.
fn shipped_dir() -> Option<PathBuf> {
    std::env::var_os("SAINT_SCANNER_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
}

/// The nuclei templates: fetched earlier, named or shipped by the host, or fetched now.
pub(super) async fn templates(host: &Host) -> Result<PathBuf, Outcome> {
    let shipped = std::env::var_os("SAINT_NUCLEI_TEMPLATES")
        .map(PathBuf::from)
        .into_iter()
        .chain(shipped_dir().map(|dir| dir.join("nuclei-templates")))
        .find(|dir| dir.is_dir());
    if let Some(folder) = shipped {
        return Ok(folder);
    }
    install::templates(&host.tools, &host.pins, &host.download)
        .await
        .map_err(|error| Outcome {
            attention: error.attention("nuclei templates", &host.tools),
            ..Outcome::unavailable(format!(
                "nuclei templates could not be installed: {}",
                error.message
            ))
        })
}

/// A scanner's executable: shipped, fetched earlier or on PATH; otherwise the pinned official
/// release is fetched once.
pub(super) async fn binary(scanner: &Scanner, host: &Host) -> Result<PathBuf, Outcome> {
    let id = scanner.id;
    let file = install::file_name(id, &install::current_host());
    let fetched = install::installed_dir(&host.tools, id, &host.pins).join(&file);
    let found = shipped_dir()
        .map(|dir| dir.join(&file))
        .into_iter()
        .chain([fetched])
        .find_map(|path| resolve_binary_path(path.to_str()?))
        .or_else(|| resolve_binary_path(id));
    if let Some(found) = found {
        return Ok(found);
    }
    let machine = install::current_host();
    install::tool(id, &host.tools, &machine, &host.pins, &host.download)
        .await
        .map_err(|error| match error.kind {
            Failure::Checksum => Outcome::failed(error.message),
            _ => Outcome {
                attention: error.attention(id, &host.tools),
                ..Outcome::unavailable(format!("{id} could not be installed: {}", error.message))
            },
        })
}

/// Not the server's own environment, which holds tokens a scanner has no need to see: only what
/// the platform needs to start a program and to find its own folders.
fn environment(scratch: &Path, home: &Path) -> Vec<(&'static str, std::ffi::OsString)> {
    let mut env: Vec<(&'static str, std::ffi::OsString)> = vec![
        (
            "LANG",
            std::env::var_os("LANG").unwrap_or_else(|| "C.UTF-8".into()),
        ),
        ("NO_COLOR", "1".into()),
        ("CI", "1".into()),
        ("HOME", home.into()),
    ];
    let mut inherit = vec!["PATH"];
    let tmp = scratch.join("tmp");
    if cfg!(windows) {
        env.extend([
            ("TEMP", tmp.clone().into_os_string()),
            ("TMP", tmp.into_os_string()),
            ("USERPROFILE", home.into()),
            ("LOCALAPPDATA", home.join("AppData").join("Local").into()),
            ("APPDATA", home.join("AppData").join("Roaming").into()),
        ]);
        inherit.extend([
            "SystemRoot",
            "ComSpec",
            "SystemDrive",
            "windir",
            "PATHEXT",
            "ProgramData",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramW6432",
            "CommonProgramFiles",
            "NUMBER_OF_PROCESSORS",
            "PROCESSOR_ARCHITECTURE",
            "OS",
        ]);
    } else {
        env.push(("TMPDIR", tmp.into_os_string()));
    }
    env.extend(
        inherit
            .into_iter()
            .filter_map(|name| Some((name, std::env::var_os(name)?))),
    );
    env
}

struct Finished {
    /// `None` when it was stopped at the time limit or by a signal.
    code: Option<i32>,
    timed_out: bool,
    stdout: String,
    stderr: String,
}

async fn execute(
    mut command: tokio::process::Command,
    limit: Duration,
) -> std::io::Result<Finished> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Its own process group, so a kill reaches every process the scanner started.
    #[cfg(unix)]
    command.process_group(0);
    let (mut child, tree) = saint_providers::process_tree::spawn(&mut command)?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let read = tokio::spawn(async move {
        let out = async {
            match stdout {
                Some(pipe) => read_limited(pipe, MAX_REPORT_BYTES).await,
                None => Vec::new(),
            }
        };
        let err = async {
            match stderr {
                Some(pipe) => read_limited(pipe, MAX_REPORT_BYTES).await,
                None => Vec::new(),
            }
        };
        tokio::join!(out, err)
    });
    let ended = tokio::time::timeout(limit, child.wait()).await;
    let timed_out = ended.is_err();
    let code = match ended {
        Ok(status) => status?.code(),
        Err(_) => {
            kill_gate_tree(&mut child, &tree);
            child.wait().await?;
            None
        }
    };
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
        code,
        timed_out,
        stdout: String::from_utf8_lossy(&out).into_owned(),
        stderr: String::from_utf8_lossy(&err).into_owned(),
    })
}

/// bwrap's own messages when the system will not let it build a sandbox.
fn sandbox_was_refused(stderr: &str) -> bool {
    let stderr = stderr.to_lowercase();
    [
        "no permissions to create new namespace",
        "creating new namespace failed",
        "setting up uid map",
        "unshare",
        "operation not permitted",
    ]
    .iter()
    .any(|message| stderr.contains(&format!("bwrap: {message}")))
}

pub(super) async fn run(scanner: &Scanner, host: &Host, job: &Job<'_>) -> Outcome {
    let binary = match binary(scanner, host).await {
        Ok(binary) => binary,
        Err(outcome) => return outcome,
    };
    let unsandboxed = host.sandbox.is_none();
    match run_binary(scanner, host, job, &binary).await {
        Ok(mut outcome) => {
            if unsandboxed && !outcome.summary.is_empty() {
                outcome.summary = format!("{}; {UNSANDBOXED_NOTE}", outcome.summary);
            }
            if unsandboxed && cfg!(target_os = "linux") {
                outcome.attention = Some(NO_BWRAP_ATTENTION.into());
            }
            outcome
        }
        Err(error) => {
            let id = scanner.id;
            let mut outcome = Outcome::failed(error.to_string());
            // Only the person can fix a file the system will not execute.
            if error.kind() == std::io::ErrorKind::PermissionDenied {
                outcome.attention = Some(format!(
                    "{id} cannot be executed here ({}). Its folder may be mounted noexec or restricted; ask an administrator, or put {id} on PATH.",
                    clip(&error.to_string(), 120)
                ));
            }
            outcome
        }
    }
}

async fn run_binary(
    scanner: &Scanner,
    host: &Host,
    job: &Job<'_>,
    binary: &Path,
) -> std::io::Result<Outcome> {
    let scratch = job.scratch.join(scanner.id);
    std::fs::create_dir_all(scratch.join("tmp"))?;
    // A dynamic scanner keeps its settings in the scratch folder, never in a shared home.
    let home = if scanner.dynamic {
        scratch.clone()
    } else {
        host.caches.join(scanner.id)
    };
    std::fs::create_dir_all(&home)?;

    let bridged = host.sandbox == Some(Kind::Bwrap);
    let given = job.dynamic.map(|(target, templates)| {
        let target = if bridged {
            target.bridged()
        } else {
            target.clone()
        };
        (target, templates)
    });
    if scanner.dynamic && given.is_none() {
        return Ok(Outcome::unavailable("No running app to scan."));
    }
    let context = Context {
        root: job.root,
        scratch: &scratch,
        inventory: job.inventory,
        dynamic: given.as_ref().map(|(target, folder)| (target, *folder)),
    };
    let Some(invocation) = (scanner.invocation)(&context) else {
        return Ok(Outcome::new(
            Status::Done,
            "Nothing in this project for it to scan.",
        ));
    };

    let egress = match job.dynamic {
        Some((target, _)) => Some(Egress::to_app(target.address(), bridged)?),
        None if scanner.egress.is_empty() => None,
        None => Some(Egress::to_hosts(scanner.egress, bridged).await?),
    };
    let mut command = match host.sandbox {
        Some(kind) => {
            let mut read_only = vec![job.root.to_path_buf()];
            read_only.extend(job.dynamic.map(|(_, templates)| templates.to_path_buf()));
            // These sit inside Saint's own folder, which the sandbox hides.
            let ours = [Some(host.tools.clone()), shipped_dir()];
            if ours.iter().flatten().any(|dir| binary.starts_with(dir)) {
                read_only.extend(binary.parent().map(Path::to_path_buf));
            }
            let writable = if scanner.dynamic {
                Vec::new()
            } else {
                vec![home.clone()]
            };
            let (launcher, args) = sandbox::launcher(
                kind,
                &sandbox::Spec {
                    home: &host.home,
                    saint_home: &host.saint_home,
                    scratch: &scratch,
                    writable: &writable,
                    read_only: &read_only,
                    egress: egress.as_ref(),
                },
            )?;
            let mut command = tokio::process::Command::new(launcher);
            command.args(args).arg(binary);
            command
        }
        None => tokio::process::Command::new(binary),
    };
    command
        .args(&invocation.args)
        .current_dir(&scratch)
        .env_clear()
        .envs(environment(&scratch, &home))
        .envs(egress.iter().flat_map(|egress| egress.env.clone()));
    let limit = if scanner.dynamic {
        DYNAMIC_TIMEOUT
    } else if scanner.egress.is_empty() {
        OFFLINE_TIMEOUT
    } else {
        ONLINE_TIMEOUT
    };
    let finished = execute(command, limit).await?;
    let refused = egress
        .map(|egress| egress.refused())
        .filter(|hosts| !hosts.is_empty())
        .map(|hosts| format!("refused hosts: {}", hosts.join(", ")));
    let describe = |parts: Vec<Option<String>>| {
        let parts: Vec<String> = parts.into_iter().flatten().collect();
        parts.join("; ")
    };

    if finished.timed_out {
        let summary = describe(vec![Some("Timed out before it finished.".into()), refused]);
        return Ok(Outcome::new(Status::Failed, summary));
    }
    let report = match invocation.output_file {
        Some(file) => {
            let bytes = read_start(&file, MAX_REPORT_BYTES).unwrap_or_default();
            String::from_utf8_lossy(&bytes).into_owned()
        }
        None => finished.stdout,
    };
    if report.trim().is_empty() {
        // A scanner that finds nothing may write nothing, but then it exits cleanly; any other
        // exit without a report is a failure, never a clean result.
        let clean = finished
            .code
            .is_some_and(|code| code == 0 || scanner.empty_exit_codes.contains(&code));
        if clean {
            let summary = describe(vec![Some("No findings.".into()), refused]);
            return Ok(Outcome::new(Status::Done, summary));
        }
        let stderr = finished.stderr.trim();
        let tail: String = {
            let skip = stderr.chars().count().saturating_sub(160);
            stderr.chars().skip(skip).collect()
        };
        let reason = match (tail.is_empty(), finished.code) {
            (false, _) => tail,
            (true, Some(code)) => format!("Exited with {code}."),
            (true, None) => "It was stopped by the system.".into(),
        };
        return Ok(Outcome {
            attention: (bridged && sandbox_was_refused(&finished.stderr))
                .then(|| BWRAP_BLOCKED_ATTENTION.into()),
            ..Outcome::new(
                Status::Failed,
                clip(&describe(vec![Some(reason), refused]), 300),
            )
        });
    }
    let root = job.root.to_string_lossy();
    let Some(findings) = (scanner.parse)(&report, &root) else {
        return Ok(Outcome::new(
            Status::Failed,
            describe(vec![Some("Its report could not be read.".into()), refused]),
        ));
    };
    let (findings, dropped) = keep_worst(findings);
    let count = findings.len();
    Ok(Outcome {
        findings,
        ..Outcome::new(
            Status::Done,
            describe(vec![
                Some(format!(
                    "{count} finding{}",
                    if count == 1 { "" } else { "s" }
                )),
                (dropped > 0).then(|| format!("{dropped} lower-severity not shown")),
                refused,
            ]),
        )
    })
}
