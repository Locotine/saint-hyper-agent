//! Descendant processes for `server.getDiagnostics` (TypeScript `readDescendantProcesses`):
//! one `ps` table, walked from the server's PID, largest resident size first.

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

/// Like TypeScript, Windows has no `ps` table here and reports no descendants; a failed
/// `ps` run also reports none rather than failing the whole diagnostics request.
pub async fn read_descendant_processes(root_pid: u32) -> Vec<ProcessRow> {
    if cfg!(windows) {
        return Vec::new();
    }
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
            root_pid,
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
        if cfg!(windows) {
            return;
        }
        let mut child = tokio::process::Command::new("sleep")
            .arg("5")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let rows = read_descendant_processes(std::process::id()).await;
        let _ = child.kill().await;
        assert!(rows.iter().any(|r| r.pid == pid), "{rows:?}");
    }
}
