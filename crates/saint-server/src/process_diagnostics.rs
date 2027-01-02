//! Descendant processes for `server.getDiagnostics` (TypeScript `readDescendantProcesses`):
//! one `ps` table, walked from the server's PID, largest resident size first. Windows has no `ps`;
//! there the list comes from the process table that finds local servers.

use serde_json::{json, Value};

/// TypeScript `MAX_DIAGNOSTIC_ARGS_CHARS`.
const MAX_ARGS_CHARS: usize = 500;

#[derive(Debug, Clone, PartialEq)]
pub struct ProcessRow {
    pub pid: u32,
    pub ppid: u32,
    pub rss_bytes: u64,
    pub virtual_size_bytes: u64,
    pub command: String,
    pub args: String,
}

impl ProcessRow {
    pub fn to_json(&self) -> Value {
        json!({
            "pid": self.pid,
            "ppid": self.ppid,
            "rssBytes": self.rss_bytes,
            "virtualSizeBytes": self.virtual_size_bytes,
            "command": self.command,
            "args": self.args,
        })
    }
}

fn redact_and_truncate(args: &str) -> String {
    let redacted = crate::thread_diagnostics::redact_process_args(args);
    if redacted.chars().count() <= MAX_ARGS_CHARS {
        return redacted;
    }
    let kept: String = redacted.chars().take(MAX_ARGS_CHARS - 15).collect();
    format!("{kept}... [truncated]")
}

/// Rows of `ps -axo pid=,ppid=,rss=,vsz=,comm=,args=`; sizes are reported in KiB.
pub fn parse_process_table(output: &str) -> Vec<ProcessRow> {
    output
        .lines()
        .filter_map(|line| {
            let mut rest = line.trim();
            let mut numbers = [0u64; 4];
            for slot in &mut numbers {
                let end = rest.find(char::is_whitespace)?;
                *slot = rest[..end].parse().ok()?;
                rest = rest[end..].trim_start();
            }
            let (command, args) = match rest.find(char::is_whitespace) {
                Some(end) => (&rest[..end], rest[end..].trim_start()),
                None => (rest, ""),
            };
            if command.is_empty() {
                return None;
            }
            Some(ProcessRow {
                pid: u32::try_from(numbers[0]).ok()?,
                ppid: u32::try_from(numbers[1]).ok()?,
                rss_bytes: numbers[2].saturating_mul(1024),
                virtual_size_bytes: numbers[3].saturating_mul(1024),
                command: command.to_string(),
                args: redact_and_truncate(args),
            })
        })
        .collect()
}

pub fn collect_descendants(rows: &[ProcessRow], root_pid: u32) -> Vec<ProcessRow> {
    let mut by_parent: std::collections::HashMap<u32, Vec<&ProcessRow>> =
        std::collections::HashMap::new();
    for row in rows {
        by_parent.entry(row.ppid).or_default().push(row);
    }
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut stack: Vec<&ProcessRow> = by_parent.get(&root_pid).cloned().unwrap_or_default();
    while let Some(row) = stack.pop() {
        // A PID reused while `ps` ran could close a loop; each process is listed once.
        if !seen.insert(row.pid) {
            continue;
        }
        out.push(row.clone());
        if let Some(children) = by_parent.get(&row.pid) {
            stack.extend(children.iter().copied());
        }
    }
    out.sort_by_key(|row| std::cmp::Reverse(row.rss_bytes));
    out
}

#[cfg(windows)]
pub async fn read_descendant_processes() -> Vec<ProcessRow> {
    use saint_providers::host_memory::{process_committed_bytes, process_rss_bytes};
    let found = crate::local_servers::descendants().await;
    let mut rows: Vec<ProcessRow> = found
        .into_iter()
        .map(|process| {
            let (program, args) = split_program(&process.command_line);
            ProcessRow {
                pid: process.pid,
                ppid: process.ppid,
                rss_bytes: process_rss_bytes(process.pid).unwrap_or(0),
                virtual_size_bytes: process_committed_bytes(process.pid).unwrap_or(0),
                command: program.to_string(),
                args: redact_and_truncate(args),
            }
        })
        .collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.rss_bytes));
    rows
}

/// The file name of the program and the rest of a Windows command line.
#[cfg(any(windows, test))]
fn split_program(command_line: &str) -> (&str, &str) {
    let line = command_line.trim();
    let (program, args) = match line.strip_prefix('"') {
        Some(quoted) => quoted.split_once('"').unwrap_or((quoted, "")),
        None => line.split_once(char::is_whitespace).unwrap_or((line, "")),
    };
    let name = program.rsplit(['\\', '/']).next().unwrap_or(program);
    (name, args.trim_start())
}

/// A failed `ps` run reports no processes rather than failing the whole diagnostics request.
#[cfg(not(windows))]
pub async fn read_descendant_processes() -> Vec<ProcessRow> {
    let output = tokio::process::Command::new("ps")
        .args(["-axo", "pid=,ppid=,rss=,vsz=,comm=,args="])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await;
    match output {
        Ok(out) => collect_descendants(
            &parse_process_table(&String::from_utf8_lossy(&out.stdout)),
            std::process::id(),
        ),
        Err(err) => {
            tracing::debug!(%err, "Could not read the process table for diagnostics");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_descendants_and_redacts_arguments() {
        let table = "  10     1  2048  4096 saint-server saint-server --port 1\n\
                     20    10   100   200 claude claude --api-key sk-123 run\n\
                     30    20  5000  6000 node node child.js\n\
                     40     1  9999  9999 other other\n\
                     junk line\n";
        let rows = parse_process_table(table);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].rss_bytes, 2048 * 1024);
        assert!(!rows[1].args.contains("sk-123"), "{}", rows[1].args);
        let descendants = collect_descendants(&rows, 10);
        let pids: Vec<u32> = descendants.iter().map(|r| r.pid).collect();
        assert_eq!(pids, vec![30, 20]);
    }

    #[tokio::test]
    async fn reads_a_real_child_process() {
        let (program, args) = if cfg!(windows) {
            ("ping", vec!["-n", "120", "127.0.0.1"])
        } else {
            ("sleep", vec!["120"])
        };
        let mut child = tokio::process::Command::new(program)
            .args(args)
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        // A busy computer can take longer to list its processes than the limit allows, which reads as
        // none at all.
        let mut rows = Vec::new();
        for _ in 0..5 {
            rows = read_descendant_processes().await;
            if !rows.is_empty() {
                break;
            }
        }
        let _ = child.kill().await;
        let row = rows.iter().find(|r| r.pid == pid);
        let row = row.unwrap_or_else(|| panic!("{rows:?}"));
        assert!(row.rss_bytes > 0, "{row:?}");
        assert!(row.command.to_lowercase().contains(program), "{row:?}");
        assert!(row.args.contains("120"), "{row:?}");
    }

    #[test]
    fn a_windows_command_line_splits_after_its_program() {
        let quoted = r#""C:\Program Files\nodejs\node.exe" server.js --port 1"#;
        assert_eq!(split_program(quoted), ("node.exe", "server.js --port 1"));
        assert_eq!(split_program("ping  -n 30"), ("ping", "-n 30"));
        assert_eq!(split_program("System"), ("System", ""));
    }
}
