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

        let deadline = Instant::now() + Duration::from_millis(1800);
        let exited = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(_) => break None,
            }
        };

        let Some(status) = exited else {
            continue;
        };
        if !status.success() {
            continue;
        }
        let mut stdout = String::new();
        if let Some(mut out) = child.stdout.take() {
            use std::io::Read;
            let _ = out.read_to_string(&mut stdout);
        }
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
