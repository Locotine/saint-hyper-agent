//! The OS sandbox a scanner runs in (TypeScript `cyberSecurity/scanners/scannerSandbox.ts`): bwrap
//! on Linux, sandbox-exec on macOS. The project is read-only, credentials are hidden, and the
//! network is cut except for one bridged loopback port. Windows has none.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;

use super::egress::Egress;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Bwrap,
    SandboxExec,
}

pub(super) fn detect() -> Option<Kind> {
    let has = |name| saint_providers::generic_cli::resolve_binary_path(name).is_some();
    if cfg!(target_os = "linux") && has("bwrap") {
        return Some(Kind::Bwrap);
    }
    if cfg!(target_os = "macos") && has("sandbox-exec") {
        return Some(Kind::SandboxExec);
    }
    None
}

/// Credentials and app data under the home folder that no scanner may read.
const HIDDEN: [&str; 21] = [
    ".ssh",
    ".aws",
    ".azure",
    ".config/gh",
    ".config/glab-cli",
    ".config/gcloud",
    ".config/opencode",
    ".local/share/opencode",
    ".local/share/keyrings",
    ".saint",
    ".saint-beta",
    ".gnupg",
    ".docker",
    ".kube",
    ".claude",
    ".claude.json",
    ".codex",
    ".gemini",
    ".git-credentials",
    ".netrc",
    ".npmrc",
];

pub(super) struct Spec<'a> {
    pub home: &'a Path,
    /// Saint's own data folder, hidden wherever it is.
    pub saint_home: &'a Path,
    /// The scanner's working folder; its `tmp` subfolder is its temp folder.
    pub scratch: &'a Path,
    /// Other folders it may write, such as its own cache.
    pub writable: &'a [PathBuf],
    /// Mounted last, so a project inside a hidden or writable folder is visible and read-only.
    pub read_only: &'a [PathBuf],
    pub egress: Option<&'a Egress>,
}

impl Spec<'_> {
    /// The folders to mount read-only. One that contains hidden entries (the home folder itself,
    /// say) stays as it is already: readable without them.
    fn shown_read_only(&self) -> impl Iterator<Item = &PathBuf> {
        self.read_only.iter().filter(|path| {
            !HIDDEN
                .iter()
                .map(|entry| self.home.join(entry))
                .chain([self.saint_home.to_path_buf()])
                .any(|hidden| hidden != **path && hidden.starts_with(path))
        })
    }
}

/// The launcher and its arguments; the scanner's own command line follows them.
pub(super) fn launcher(kind: Kind, spec: &Spec) -> std::io::Result<(&'static str, Vec<String>)> {
    match kind {
        Kind::Bwrap => Ok(("bwrap", bwrap_args(spec)?)),
        Kind::SandboxExec => Ok(("sandbox-exec", vec!["-p".into(), seatbelt_profile(spec)])),
    }
}

/// Mounts the home folder's entries one by one, leaving the hidden ones out.
fn mount_home(home: &Path, relative: &Path, args: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(home.join(relative)) else {
        return;
    };
    for entry in entries.flatten() {
        let relative = relative.join(entry.file_name());
        if HIDDEN.iter().any(|hidden| Path::new(hidden) == relative) {
            continue;
        }
        let Some(path) = entry.path().to_str().map(str::to_string) else {
            continue;
        };
        if HIDDEN.iter().any(|h| Path::new(h).starts_with(&relative)) {
            args.extend(["--dir".into(), path]);
            mount_home(home, &relative, args);
            continue;
        }
        match std::fs::read_link(entry.path()) {
            Ok(target) => {
                let target = target.to_string_lossy().into_owned();
                args.extend(["--symlink".into(), target, path]);
            }
            Err(_) => args.extend(["--ro-bind-try".into(), path.clone(), path]),
        }
    }
}

fn bwrap_args(spec: &Spec) -> std::io::Result<Vec<String>> {
    let mut args: Vec<String> = ["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"]
        .map(String::from)
        .to_vec();
    let shown = |path: &Path| path.to_string_lossy().into_owned();
    // `/run` holds the sockets of the session (keyring, SSH agent) and of container engines, which
    // are reachable by path whatever the network says.
    for folder in ["/tmp", "/run"] {
        if Path::new(folder).is_dir() {
            args.extend(["--tmpfs".into(), folder.into()]);
        }
    }
    // Where NixOS keeps its programs.
    let system = "/run/current-system";
    args.extend(["--ro-bind-try", system, system].map(String::from));
    args.extend(["--tmpfs".into(), shown(spec.home)]);
    mount_home(spec.home, Path::new(""), &mut args);
    args.extend(["--tmpfs".into(), shown(spec.saint_home)]);
    let mut bind = |option: &str, path: &Path| {
        args.extend([option.to_string(), shown(path), shown(path)]);
    };
    bind("--bind", spec.scratch);
    for folder in spec.writable {
        bind("--bind", folder);
    }
    for path in spec.shown_read_only() {
        bind("--ro-bind", path);
    }
    let bridge = spec.egress.and_then(|egress| egress.bridge.as_ref());
    let relay = std::env::current_exe()?;
    if let Some(bridge) = bridge {
        bind("--ro-bind", &relay);
        bind("--bind", bridge.socket.parent().unwrap_or(&bridge.socket));
    }
    args.extend(
        [
            "--unshare-net",
            // Hides the server's process, whose environment holds its tokens, and takes every
            // process of the scanner down with the sandbox.
            "--unshare-pid",
            "--die-with-parent",
            "--new-session",
            "--setenv",
            "TMPDIR",
        ]
        .map(String::from),
    );
    args.extend([
        shown(&spec.scratch.join("tmp")),
        "--chdir".into(),
        shown(spec.scratch),
    ]);
    if let Some(bridge) = bridge {
        args.push("--".into());
        args.push(shown(&relay));
        args.extend(RELAY_COMMAND.map(String::from));
        args.push(serde_json::to_string(&Relay {
            port: bridge.port,
            socket: bridge.socket.clone(),
        })?);
    }
    args.push("--".into());
    Ok(args)
}

fn seatbelt_profile(spec: &Spec) -> String {
    let quoted = |path: &Path| {
        let text = path.to_string_lossy();
        format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
    };
    // The kernel matches real paths, and `/var` and `/tmp` are links on macOS.
    let subpaths = |paths: &[PathBuf]| {
        let mut rules: Vec<String> = Vec::new();
        for path in paths {
            for path in [Some(path.clone()), path.canonicalize().ok()] {
                let rule = path.map(|path| format!("(subpath {})", quoted(&path)));
                rules.extend(rule.filter(|rule| !rules.contains(rule)));
            }
        }
        rules.join(" ")
    };
    let mut hidden: Vec<PathBuf> = HIDDEN.iter().map(|entry| spec.home.join(entry)).collect();
    hidden.push(spec.home.join("Library/Keychains"));
    hidden.push(spec.saint_home.to_path_buf());
    let mut writable = vec![spec.scratch.to_path_buf()];
    writable.extend_from_slice(spec.writable);
    let mut profile = vec![
        "(version 1)".to_string(),
        "(allow default)".into(),
        "(deny file-write*)".into(),
        format!(
            "(allow file-write* {} (literal \"/dev/null\") (regex #\"^/dev/tty\"))",
            subpaths(&writable)
        ),
        format!("(deny file-read* file-write* {})", subpaths(&hidden)),
        format!("(allow file-read* file-write* {})", subpaths(&writable)),
    ];
    let read_only: Vec<PathBuf> = spec.shown_read_only().cloned().collect();
    if !read_only.is_empty() {
        let paths = subpaths(&read_only);
        profile.push(format!("(allow file-read* {paths})"));
        profile.push(format!("(deny file-write* {paths})"));
    }
    profile.push("(deny network*)".into());
    if let Some(egress) = spec.egress {
        profile.push(format!(
            "(allow network-outbound (remote ip \"localhost:{}\"))",
            egress.port
        ));
    }
    profile.join("\n")
}

// ---------------------------------------------------------------------------
// Relay
// ---------------------------------------------------------------------------

const RELAY_COMMAND: [&str; 2] = ["cyber-security", "relay"];

#[derive(Serialize, Deserialize)]
struct Relay {
    port: u16,
    socket: PathBuf,
}

pub(super) fn is_relay_command(args: &[String]) -> bool {
    args.len() > RELAY_COMMAND.len() && args.iter().zip(RELAY_COMMAND).all(|(a, b)| a == b)
}

/// Runs inside the sandbox: carries one loopback port to the Unix socket the server listens on,
/// then runs the scanner and ends with its exit code.
pub(super) async fn run_relay(args: &[String]) -> i32 {
    let [spec, separator, command, rest @ ..] = &args[RELAY_COMMAND.len()..] else {
        eprintln!("saint relay: bad arguments");
        return 2;
    };
    let Ok(relay) = serde_json::from_str::<Relay>(spec) else {
        eprintln!("saint relay: bad arguments");
        return 2;
    };
    if separator != "--" {
        eprintln!("saint relay: bad arguments");
        return 2;
    }
    let listener = match TcpListener::bind(("127.0.0.1", relay.port)).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("saint relay: {error}");
            return 127;
        }
    };
    tokio::spawn(carry(listener, relay.socket));
    match tokio::process::Command::new(command)
        .args(rest)
        .status()
        .await
    {
        Ok(status) => status.code().unwrap_or(128),
        Err(error) => {
            eprintln!("saint relay: {error}");
            127
        }
    }
}

#[cfg(unix)]
async fn carry(listener: TcpListener, socket: PathBuf) {
    while let Ok((mut client, _)) = listener.accept().await {
        let socket = socket.clone();
        tokio::spawn(async move {
            if let Ok(mut upstream) = tokio::net::UnixStream::connect(socket).await {
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            }
        });
    }
}

#[cfg(not(unix))]
async fn carry(_listener: TcpListener, _socket: PathBuf) {}

#[cfg(test)]
mod tests {
    use super::*;

    // Windows has no sandbox to mount a home into.
    #[cfg(unix)]
    #[test]
    fn hides_credentials_and_keeps_the_rest_of_home() {
        let home = super::super::install::tests::scratch();
        for path in [
            ".ssh/id",
            ".config/gh/hosts.yml",
            ".config/app/a",
            "go/bin/x",
        ] {
            let path = home.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }
        let mut args = Vec::new();
        mount_home(&home, Path::new(""), &mut args);
        let mounted = |relative: &str| args.contains(&home.join(relative).to_string_lossy().into());
        assert!(mounted("go") && mounted(".config") && mounted(".config/app"));
        assert!(!mounted(".ssh") && !mounted(".config/gh"));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_macos_profile_denies_the_network_and_writes_to_the_project() {
        let read_only = [PathBuf::from("/Users/me/pro\"ject")];
        let spec = Spec {
            home: Path::new("/Users/me"),
            saint_home: Path::new("/Users/me/.saint"),
            scratch: Path::new("/Users/me/.saint/scratch"),
            writable: &[],
            read_only: &read_only,
            egress: None,
        };
        let profile = seatbelt_profile(&spec);
        assert!(profile.ends_with("(deny network*)"));
        assert!(profile.contains(r#"(deny file-write* (subpath "/Users/me/pro\"ject"))"#));
        assert!(profile.contains(r#"(subpath "/Users/me/.ssh")"#));
    }
}
