//! Login-shell PATH hydration for standalone and remote `saint-server`.
//!
//! Mirrors `apps/server/src/os-jank.ts`: non-interactive shells (systemd, launchd,
//! SSH non-login exec, packaged desktop apps) often miss `~/.local/bin`, `/opt/homebrew/bin`,
//! `/usr/local/bin`, nvm/fnm/mise shims, etc. Hydrating once at startup guarantees that
//! `claude`, `agy`, `codex`, `gitlab-login`, `gh`, `git`, and editor binaries resolve reliably.

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::collections::HashSet;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::path::Path;
use std::path::PathBuf;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::process::{Command, Stdio};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::time::{Duration, Instant};

#[cfg(any(target_os = "macos", target_os = "linux"))]
const START_MARKER: &str = "__SAINT_PATH_START__";
#[cfg(any(target_os = "macos", target_os = "linux"))]
const END_MARKER: &str = "__SAINT_PATH_END__";
#[cfg(any(target_os = "macos", target_os = "linux"))]
const PROBE_LIMIT: Duration = Duration::from_millis(1800);

pub fn hydrate_process_path() {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let already_hydrated = std::env::var("SAINT_SHELL_ENV_HYDRATED")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

        let mut shell_path: Option<String> = None;
        if !already_hydrated {
            for candidate in login_shell_candidates() {
                if let Some(p) = probe_login_shell_path(&candidate) {
                    shell_path = Some(p);
                    break;
                }
            }

            #[cfg(target_os = "macos")]
            if shell_path.is_none() {
                shell_path = probe_launchctl_path();
            }
        }

        let current_path = std::env::var("PATH").unwrap_or_default();
        let fallback_dirs = well_known_tool_dirs();
        let merged = merge_paths(shell_path.as_deref(), &current_path, &fallback_dirs);
        if !merged.is_empty() {
            std::env::set_var("PATH", &merged);
        }
        std::env::set_var("SAINT_SHELL_ENV_HYDRATED", "1");
    }
    // An app opened from the Dock has no locale, and a shell without one mangles what is not
    // ASCII. Terminal.app sets it too.
    #[cfg(target_os = "macos")]
    {
        let unset = |name| std::env::var_os(name).map_or(true, |value| value.is_empty());
        if ["LC_ALL", "LC_CTYPE", "LANG"].into_iter().all(unset) {
            std::env::set_var("LANG", "en_US.UTF-8");
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn login_shell_candidates() -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |s: String| {
        let trimmed = s.trim().to_string();
        if !trimmed.is_empty() && Path::new(&trimmed).is_file() && seen.insert(trimmed.clone()) {
            out.push(trimmed);
        }
    };
    if let Ok(sh) = std::env::var("SHELL") {
        push(sh);
    }
    #[cfg(target_os = "macos")]
    {
        push("/bin/zsh".to_string());
        push("/bin/bash".to_string());
    }
    #[cfg(target_os = "linux")]
    {
        push("/bin/bash".to_string());
        push("/bin/zsh".to_string());
    }
    push("/bin/sh".to_string());
    out
}

/// What a probe prints up to its end marker. A daemon that an rc file starts keeps the pipe open
/// after the shell is gone, so the end of the output says nothing.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn read_probe(mut out: std::process::ChildStdout, limit: Duration) -> String {
    use std::io::Read;
    let (send, printed) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = out.read(&mut buf) {
            if send.send(buf[..n].to_vec()).is_err() {
                return;
            }
        }
    });
    let deadline = Instant::now() + limit;
    let mut bytes = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok(part) = printed.recv_timeout(left) else {
            return String::from_utf8_lossy(&bytes).into_owned();
        };
        bytes.extend(part);
        let text = String::from_utf8_lossy(&bytes);
        if text.contains(END_MARKER) {
            return text.into_owned();
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn probe_login_shell_path(shell: &str) -> Option<String> {
    let script = format!("printf '{START_MARKER}%s{END_MARKER}' \"$PATH\"");
    // Try interactive login shell first (sources ~/.zshrc / ~/.bashrc where nvm/mise/local bins live),
    // with a tight timeout so slow rc files never block startup, then fall back to non-interactive login shell.
    let arg_sets: &[&[&str]] = if shell.ends_with("/sh") {
        &[&["-lc", &script]]
    } else {
        &[&["-ilc", &script], &["-lc", &script]]
    };

    for args in arg_sets {
        let Ok(mut child) = Command::new(shell)
            .args(*args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env("TERM", "dumb")
            .env("SAINT_PATH_PROBE", "1")
            .spawn()
        else {
            continue;
        };

        let stdout = child
            .stdout
            .take()
            .map(|out| read_probe(out, PROBE_LIMIT))
            .unwrap_or_default();
        let _ = child.kill();
        let _ = child.wait();
        if let Some(start) = stdout.find(START_MARKER) {
            let rest = &stdout[start + START_MARKER.len()..];
            if let Some(end) = rest.find(END_MARKER) {
                let extracted = rest[..end].trim();
                if !extracted.is_empty() {
                    return Some(extracted.to_string());
                }
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn probe_launchctl_path() -> Option<String> {
    let output = Command::new("/bin/launchctl")
        .args(["getenv", "PATH"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let val = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if val.is_empty() {
        None
    } else {
        Some(val)
    }
}

pub fn well_known_tool_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let home_path = saint_providers::generic_cli::resolve_user_home();
    if home_path != std::path::Path::new(".") {
        dirs.push(home_path.join(".gemini/antigravity-cli/bin"));
        dirs.push(home_path.join(".local/bin"));
        dirs.push(home_path.join(".claude/local"));
        dirs.push(home_path.join(".cargo/bin"));
        dirs.push(home_path.join(".bun/bin"));
        dirs.push(home_path.join(".npm-global/bin"));
        dirs.push(home_path.join(".local/share/pnpm"));
        dirs.push(home_path.join(".local/share/mise/shims"));
        dirs.push(home_path.join(".volta/bin"));
        dirs.push(home_path.join(".asdf/shims"));
        dirs.push(home_path.join(".fnm/current/bin"));
        dirs.push(home_path.join("go/bin"));
        dirs.push(home_path.join("bin"));

        // Include newest nvm-installed Node bin directory if present.
        let nvm_versions = home_path.join(".nvm/versions/node");
        if let Ok(rd) = std::fs::read_dir(&nvm_versions) {
            let mut versions: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path().join("bin"))
                .filter(|p| p.is_dir())
                .collect();
            versions.sort();
            if let Some(latest) = versions.pop() {
                dirs.push(latest);
            }
        }
    }
    #[cfg(unix)]
    {
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/opt/homebrew/sbin"));
        dirs.push(PathBuf::from("/opt/homebrew/opt/rustup/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
        dirs.push(PathBuf::from("/usr/local/sbin"));
        dirs.push(PathBuf::from("/usr/bin"));
        dirs.push(PathBuf::from("/bin"));
    }
    dirs
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn merge_paths(shell_path: Option<&str>, current_path: &str, fallbacks: &[PathBuf]) -> String {
    let mut ordered: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();

    let mut add_entry = |p: PathBuf| {
        if p.as_os_str().is_empty() {
            return;
        }
        if seen.insert(p.clone()) {
            ordered.push(p);
        }
    };

    if let Some(sp) = shell_path {
        for p in std::env::split_paths(sp) {
            add_entry(p);
        }
    }
    for p in std::env::split_paths(current_path) {
        add_entry(p);
    }
    for p in fallbacks {
        if p.is_dir() {
            add_entry(p.clone());
        }
    }

    std::env::join_paths(ordered)
        .ok()
        .map(|os| os.to_string_lossy().into_owned())
        .unwrap_or_else(|| current_path.to_string())
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;

    #[test]
    fn a_daemon_of_the_rc_file_does_not_hold_the_probe() {
        let script = format!("sleep 30 & printf '{START_MARKER}/x{END_MARKER}'");
        let mut child = Command::new("/bin/sh")
            .args(["-c", &script])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let started = Instant::now();
        let printed = read_probe(child.stdout.take().unwrap(), Duration::from_secs(10));
        assert!(started.elapsed() < Duration::from_secs(9));
        assert!(printed.contains(END_MARKER));
        let _ = child.wait();
    }
}
