//! Process-tree containment for spawned CLIs.
//!
//! On Windows, killing a child only stops that process. Provider CLIs installed as npm shims
//! (`claude.cmd`, `codex.cmd`) run `cmd.exe`, which starts `node`; killing `cmd.exe` leaves
//! `node` running with the workspace as its current directory, so the folder cannot be deleted
//! (EPERM) until it finishes. Job objects with `KILL_ON_JOB_CLOSE` stop the whole tree.
//!
//! - [`contain_current_process`] puts the server in a job once at startup, so every descendant
//!   dies when the server exits for any reason (graceful shutdown, panic, or being killed).
//! - [`ChildTree`] gives one spawned child its own nested job, so dropping or killing it during
//!   a turn also stops that child's descendants.
//! - [`detached_creation_flags`] is for programs that must outlive the server, such as an editor.
//!
//! On other platforms these are no-ops: open handles there do not block deleting a directory.

/// Contains the current process and its future descendants in a kill-on-close job.
/// Returns `false` if containment is unavailable; the caller keeps running without it.
pub fn contain_current_process() -> bool {
    imp::contain_current_process()
}

/// Whether [`contain_current_process`] succeeded in this process.
pub fn is_contained() -> bool {
    imp::is_contained()
}

/// Creation flags that let a launched program outlive the server (`0` when not needed).
pub fn detached_creation_flags() -> u32 {
    imp::detached_creation_flags()
}

/// Spawns a hidden-window child whose whole tree is stopped with the returned guard.
///
/// On Windows the child starts suspended, joins its own job, and only then runs, so nothing
/// it starts can escape the job. Any creation flags set on `cmd` earlier are replaced by
/// `CREATE_NO_WINDOW | CREATE_SUSPENDED`.
pub fn spawn(
    cmd: &mut tokio::process::Command,
) -> std::io::Result<(tokio::process::Child, ChildTree)> {
    imp::spawn(cmd, false)
}

/// [`spawn`] for an agent: with `lower`, it and what it starts give way to other programs
/// when the CPU is busy. A child that already runs at a lower priority keeps it.
pub fn spawn_agent(
    cmd: &mut tokio::process::Command,
    lower: bool,
) -> std::io::Result<(tokio::process::Child, ChildTree)> {
    imp::spawn(cmd, lower)
}

/// Kills a child's whole process tree when dropped or when [`ChildTree::kill`] is called.
/// Hold it for as long as the child it was attached to.
pub struct ChildTree {
    #[cfg_attr(not(windows), allow(dead_code))]
    job: Option<imp::Job>,
}

impl ChildTree {
    /// Attaches a child that is already running. Prefer [`spawn`], which closes the window
    /// in which the child could start a process before joining the job. If the job cannot be
    /// created, the guard does nothing and the server-wide job still stops the tree when the
    /// server exits.
    pub fn attach(child: &tokio::process::Child) -> Self {
        Self {
            job: imp::attach_child(child),
        }
    }

    /// Stops every process still in the tree.
    pub fn kill(&self) {
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, CREATE_BREAKAWAY_FROM_JOB};
    use windows_sys::Win32::System::Threading::{
        OpenThread, ResumeThread, BELOW_NORMAL_PRIORITY_CLASS, CREATE_SUSPENDED,
        THREAD_SUSPEND_RESUME,
    };

    static CONTAINED: AtomicBool = AtomicBool::new(false);

    /// An owned job handle. Closing the last handle kills every process in the job.
    pub struct Job(HANDLE);

    // SAFETY: a job handle is a kernel object handle usable from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        fn new(extra_limits: u32) -> Option<Self> {
            // SAFETY: null attributes and name create an unnamed job with default security.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return None;
            }
            let job = Job(handle);
            // SAFETY: zeroed is a valid value for this plain C struct.
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | extra_limits;
            // SAFETY: info points to a live struct of the size passed.
            let ok = unsafe {
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    std::ptr::from_ref(&info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            (ok != 0).then_some(job)
        }

        fn assign(&self, process: HANDLE) -> bool {
            // SAFETY: both handles are valid for the duration of the call.
            unsafe { AssignProcessToJobObject(self.0, process) != 0 }
        }

        pub fn terminate(&self) {
            // SAFETY: the job handle is valid until drop.
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle is owned and closed exactly once. With KILL_ON_JOB_CLOSE,
            // closing the last handle terminates any process left in the job.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    pub fn contain_current_process() -> bool {
        if CONTAINED.load(Ordering::SeqCst) {
            return true;
        }
        // BREAKAWAY_OK lets detached launches (editors) opt out with CREATE_BREAKAWAY_FROM_JOB.
        let Some(job) = Job::new(JOB_OBJECT_LIMIT_BREAKAWAY_OK) else {
            return false;
        };
        // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing.
        // Nested jobs (Windows 8+) allow this even when a parent already put us in a job.
        if !job.assign(unsafe { GetCurrentProcess() }) {
            return false;
        }
        // Keep the handle open for the rest of the process; the OS closes it on exit,
        // which is what stops the tree.
        std::mem::forget(job);
        CONTAINED.store(true, Ordering::SeqCst);
        true
    }

    pub fn is_contained() -> bool {
        CONTAINED.load(Ordering::SeqCst)
    }

    pub fn detached_creation_flags() -> u32 {
        // Only ask to break away from our own job, which allows it. A job we did not create
        // may forbid breakaway, and then CreateProcess would fail.
        if is_contained() {
            CREATE_BREAKAWAY_FROM_JOB
        } else {
            0
        }
    }

    pub fn attach_child(child: &tokio::process::Child) -> Option<Job> {
        let process = child.raw_handle()? as HANDLE;
        let job = Job::new(0)?;
        job.assign(process).then_some(job)
    }

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    pub fn spawn(
        cmd: &mut tokio::process::Command,
        lower: bool,
    ) -> std::io::Result<(tokio::process::Child, super::ChildTree)> {
        let priority = if lower { BELOW_NORMAL_PRIORITY_CLASS } else { 0 };
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED | priority);
        let mut child = cmd.spawn()?;
        let job = attach_child(&child);
        let resumed = child.id().is_some_and(resume_main_thread);
        if !resumed {
            // A child left suspended would hang its caller forever.
            let err = std::io::Error::last_os_error();
            let _ = child.start_kill();
            return Err(std::io::Error::new(
                err.kind(),
                format!("could not resume the new process: {err}"),
            ));
        }
        Ok((child, super::ChildTree { job }))
    }

    /// Resumes the only thread of a process created with `CREATE_SUSPENDED`.
    fn resume_main_thread(pid: u32) -> bool {
        // SAFETY: the snapshot handle is checked and closed; THREADENTRY32 is a plain C struct
        // whose dwSize is set before use as the API requires.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return false;
            }
            let mut entry: THREADENTRY32 = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
            let mut resumed = false;
            let mut more = Thread32First(snapshot, &mut entry) != 0;
            while more {
                if entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if !thread.is_null() {
                        resumed |= ResumeThread(thread) != u32::MAX;
                        CloseHandle(thread);
                    }
                }
                more = Thread32Next(snapshot, &mut entry) != 0;
            }
            CloseHandle(snapshot);
            resumed
        }
    }
}

#[cfg(not(windows))]
mod imp {
    #[cfg(unix)]
    const AGENT_NICENESS: i32 = 5;

    pub struct Job;

    pub fn spawn(
        cmd: &mut tokio::process::Command,
        lower: bool,
    ) -> std::io::Result<(tokio::process::Child, super::ChildTree)> {
        #[cfg(unix)]
        if lower {
            // Before exec: on Linux the value belongs to each thread, so the agent's own
            // threads would miss a later change.
            // SAFETY: only makes system calls, which are safe between fork and exec.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::getpriority(libc::PRIO_PROCESS, 0) < AGENT_NICENESS {
                        // An agent at normal priority still works.
                        libc::setpriority(libc::PRIO_PROCESS, 0, AGENT_NICENESS);
                    }
                    Ok(())
                });
            }
        }
        #[cfg(not(unix))]
        let _ = lower;
        Ok((cmd.spawn()?, super::ChildTree { job: None }))
    }

    pub fn contain_current_process() -> bool {
        false
    }

    pub fn is_contained() -> bool {
        false
    }

    pub fn detached_creation_flags() -> u32 {
        0
    }

    pub fn attach_child(_child: &tokio::process::Child) -> Option<Job> {
        None
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    use tokio::io::AsyncBufReadExt;

    fn process_alive(pid: u32) -> bool {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .expect("tasklist");
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    }

    /// An npm-shim-shaped command: cmd.exe starts a grandchild that prints its PID and waits.
    fn shim_command() -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("cmd");
        // raw_arg keeps the cmd.exe quoting intact, as an npm shim would see it.
        cmd.raw_arg("/C powershell -NoProfile -Command \"Write-Output $PID; Start-Sleep 60\"")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        cmd
    }

    async fn grandchild_pid(child: &mut tokio::process::Child) -> u32 {
        let stdout = child.stdout.take().expect("stdout");
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        let line = tokio::time::timeout(Duration::from_secs(30), lines.next_line())
            .await
            .expect("grandchild pid in time")
            .expect("read")
            .expect("line");
        line.trim().parse().expect("pid")
    }

    async fn assert_exits(pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while process_alive(pid) {
            assert!(Instant::now() < deadline, "grandchild {pid} survived");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Dropping the guard stops the grandchild too, which `kill_on_drop` alone does not do.
    #[tokio::test]
    async fn dropping_spawned_tree_kills_grandchildren() {
        let mut cmd = shim_command();
        let (mut child, tree) = spawn(&mut cmd).expect("spawn cmd");
        assert!(tree.job.is_some(), "job object should attach");
        let grandchild = grandchild_pid(&mut child).await;
        assert!(process_alive(grandchild));

        drop(tree);
        drop(child);
        assert_exits(grandchild).await;
    }

    /// `kill` stops the tree while the caller still holds the child, as turn cancel does.
    #[tokio::test]
    async fn kill_stops_tree_and_child_reports_exit() {
        let mut cmd = shim_command();
        let (mut child, tree) = spawn(&mut cmd).expect("spawn cmd");
        let grandchild = grandchild_pid(&mut child).await;

        tree.kill();
        let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("child exits after kill")
            .expect("wait");
        assert!(!status.success());
        assert_exits(grandchild).await;
    }

    /// A child that is already running can still be attached.
    #[tokio::test]
    async fn attach_contains_running_child() {
        let mut child = shim_command().spawn().expect("spawn cmd");
        let tree = ChildTree::attach(&child);
        assert!(tree.job.is_some(), "job object should attach");
        let grandchild = grandchild_pid(&mut child).await;

        drop(tree);
        drop(child);
        assert_exits(grandchild).await;
    }

    /// A missing program is still an ordinary spawn error, not a hang.
    #[tokio::test]
    async fn spawn_reports_missing_program() {
        let mut cmd = tokio::process::Command::new("saint-no-such-program-xyz");
        assert!(spawn(&mut cmd).is_err());
    }
}
