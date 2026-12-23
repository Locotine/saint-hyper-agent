//! The processes below a terminal's shell (TypeScript `subprocessActivity.ts` and
//! `processTreeKiller.ts`).

use std::collections::HashMap;

use crate::identity;

/// Shells and what only holds them, which are not work of their own.
const SHELLS: [&str; 15] = [
    "bash",
    "cmd",
    "conhost",
    "dash",
    "fish",
    "ksh",
    "login",
    "nu",
    "powershell",
    "pwsh",
    "screen",
    "sh",
    "tcsh",
    "tmux",
    "zsh",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Process {
    pub pid: u32,
    pub command: String,
}

/// Every process of the system, by its parent.
pub(crate) struct Snapshot(HashMap<u32, Vec<Process>>);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Activity {
    /// Something other than a shell runs.
    pub running: bool,
    pub coding_agent: bool,
    /// Something that is neither a shell nor a coding agent.
    pub other: bool,
}

fn is_shell(command: &str) -> bool {
    let command = command.trim_start();
    let program = match command
        .strip_prefix('"')
        .and_then(|rest| rest.split_once('"'))
    {
        Some((program, _)) => program,
        None => command.split_whitespace().next().unwrap_or_default(),
    };
    let name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_lowercase();
    // A login shell names itself `-zsh`.
    let name = name.trim_start_matches('-');
    let name = name.strip_suffix(".exe").unwrap_or(name);
    SHELLS.contains(&name)
}

impl Snapshot {
    fn new(rows: impl IntoIterator<Item = (u32, u32, String)>) -> Self {
        let mut by_parent: HashMap<u32, Vec<Process>> = HashMap::new();
        for (pid, ppid, command) in rows {
            if pid != ppid {
                by_parent
                    .entry(ppid)
                    .or_default()
                    .push(Process { pid, command });
            }
        }
        Self(by_parent)
    }

    /// The processes below `root`, parents first.
    pub fn below(&self, root: u32) -> Vec<Process> {
        let mut found: Vec<Process> = Vec::new();
        let mut parents = vec![root];
        while let Some(parent) = parents.pop() {
            for child in self.0.get(&parent).into_iter().flatten() {
                // A pid reused while the list was read could close a loop.
                if child.pid != root && found.iter().all(|seen| seen.pid != child.pid) {
                    parents.push(child.pid);
                    found.push(child.clone());
                }
            }
        }
        found
    }

    #[cfg_attr(windows, allow(dead_code))]
    fn command(&self, pid: u32) -> Option<&str> {
        let mut all = self.0.values().flatten();
        all.find(|process| process.pid == pid)
            .map(|process| process.command.as_str())
    }

    /// Whether `pid` is still the process it was here.
    #[cfg(unix)]
    pub fn runs_on(&self, later: &Self, pid: u32) -> bool {
        self.command(pid).is_some() && self.command(pid) == later.command(pid)
    }

    pub fn activity(&self, root: u32) -> Activity {
        let mut activity = Activity::default();
        for process in self.below(root) {
            let agent = identity::of_process(&process.command).is_some();
            let shell = is_shell(&process.command);
            activity.coding_agent |= agent;
            activity.other |= !agent && !shell;
            activity.running |= !shell;
        }
        activity
    }

    /// `None` when the system does not say; that is no proof that nothing runs.
    #[cfg(target_os = "linux")]
    pub fn take() -> Option<Self> {
        let rows = std::fs::read_dir("/proc")
            .ok()?
            .flatten()
            .filter_map(|entry| {
                let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
                let stat = std::fs::read_to_string(entry.path().join("stat")).ok()?;
                // The name can hold spaces and parentheses; the state and the parent come after it.
                let (head, tail) = stat.rsplit_once(')')?;
                let mut tail = tail.split_whitespace();
                if tail.next()? == "Z" {
                    return None;
                }
                let ppid = tail.next()?.parse().ok()?;
                let line = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
                let line = String::from_utf8_lossy(&line).replace('\0', " ");
                let command = match line.trim() {
                    "" => head.split_once('(')?.1.to_string(),
                    line => line.to_string(),
                };
                Some((pid, ppid, command))
            });
        Some(Self::new(rows))
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    pub fn take() -> Option<Self> {
        let output = std::process::Command::new("ps")
            .args(["-axww", "-o", "pid=,ppid=,command="])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        Some(Self::new(text.lines().filter_map(|line| {
            let (pid, rest) = line.trim().split_once(char::is_whitespace)?;
            let (ppid, command) = rest.trim().split_once(char::is_whitespace)?;
            Some((
                pid.parse().ok()?,
                ppid.parse().ok()?,
                command.trim().to_string(),
            ))
        })))
    }

    /// Windows names the programs only, so an agent started by `node` counts as other work.
    #[cfg(windows)]
    pub fn take() -> Option<Self> {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        };
        // SAFETY: the snapshot handle is checked, read with a correctly sized entry and closed.
        unsafe {
            let handle = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if handle == INVALID_HANDLE_VALUE {
                return None;
            }
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = u32::try_from(std::mem::size_of::<PROCESSENTRY32W>()).ok()?;
            let mut rows = Vec::new();
            let mut more = Process32FirstW(handle, &mut entry);
            while more != 0 {
                let name = &entry.szExeFile;
                let end = name.iter().position(|c| *c == 0).unwrap_or(name.len());
                let command = format!("\"{}\"", String::from_utf16_lossy(&name[..end]));
                rows.push((entry.th32ProcessID, entry.th32ParentProcessID, command));
                more = Process32NextW(handle, &mut entry);
            }
            CloseHandle(handle);
            Some(Self::new(rows))
        }
    }
}

/// Asks processes to end, or ends them. A pid that now belongs to another command is left alone.
#[cfg(unix)]
pub(crate) fn signal(processes: &[Process], now: &Snapshot, signal: libc::c_int) {
    for process in processes.iter().rev() {
        if now.command(process.pid) != Some(process.command.as_str()) {
            continue;
        }
        if let Ok(pid) = libc::pid_t::try_from(process.pid) {
            // SAFETY: only sends a signal to a process seen below the terminal's own shell.
            unsafe { libc::kill(pid, signal) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(pid: u32, ppid: u32, command: &str) -> (u32, u32, String) {
        (pid, ppid, command.to_string())
    }

    #[test]
    fn shells_agents_and_other_work_are_told_apart() {
        let seen = Snapshot::new([
            row(2, 1, "-zsh"),
            row(3, 2, "node /opt/@anthropic-ai/claude-code/cli.js"),
            row(4, 3, "/bin/sh -c make"),
            row(5, 4, "make"),
            row(11, 10, "\"C:\\Windows\\cmd.exe\" /k"),
            row(21, 20, "claude --resume"),
            // A loop.
            row(30, 31, "a"),
            row(31, 30, "b"),
        ]);
        let all = Activity {
            running: true,
            coding_agent: true,
            other: true,
        };
        assert_eq!(seen.activity(1), all);
        assert_eq!(seen.activity(10), Activity::default());
        assert_eq!(
            seen.activity(20),
            Activity {
                other: false,
                ..all
            }
        );
        assert_eq!(seen.activity(99), Activity::default());
        assert_eq!(seen.below(30).len(), 1);
    }

    #[test]
    fn this_process_is_in_the_snapshot() {
        let me = std::process::id();
        let seen = Snapshot::take().unwrap();
        assert!(seen.0.values().flatten().any(|process| process.pid == me));
    }
}
