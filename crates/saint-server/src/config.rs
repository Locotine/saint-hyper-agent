//! CLI flag and environment configuration for standalone `saint-server`.
//!
//! 100% compatible with the legacy TypeScript `apps/server` flags so desktop,
//! CLI, and scripts can swap in the native Rust binary seamlessly.

use std::path::PathBuf;

use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub base_dir: PathBuf,
    pub state_dir: PathBuf,
    pub db_path: PathBuf,
    pub settings_path: PathBuf,
    pub keybindings_path: PathBuf,
    pub attachments_dir: PathBuf,
    pub worktrees_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub static_dir: PathBuf,
    pub cwd: PathBuf,
    pub home_dir: PathBuf,
    pub chat_workspace_root: PathBuf,
    pub groups_workspace_root: PathBuf,
    pub studio_workspace_root: PathBuf,
    pub auth_token: Option<String>,
    pub public_url: Option<String>,
    pub allow_insecure_remote: bool,
    pub client_scoped: bool,
    pub no_browser: bool,
    pub mode: String,
    pub upstream_url: Option<String>,
    pub server_instance_id: String,
    pub server_build: String,
}

const USAGE: &str = "Usage: saint-server [options]
       saint-server mcp <pair|serve> [options]

  --port <port>             Port to listen on
  --host <address>          Address to listen on
  --home-dir <folder>       Data folder (default: ~/.saint)
  --auth-token <token>      Token that clients must send
  --public-url <url>        Address that other devices use
  --allow-insecure-remote   Allow other devices without HTTPS
  --static-dir <folder>     Folder of the web app
  --mode <web|desktop>      How the server is used
  --no-browser              Do not open a browser
  --version                 Show the version
  --help                    Show this help";

/// What `--version` and `--help` print, or why the arguments are refused. A server that ignored
/// an argument would start on the user's real data instead.
pub fn check_args(args: &[String]) -> Result<Option<String>, String> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" | "-V" => {
                return Ok(Some(format!("saint-server {}", env!("CARGO_PKG_VERSION"))))
            }
            "--help" | "-h" => return Ok(Some(USAGE.to_string())),
            "--allow-insecure-remote" | "--no-browser" => {}
            "--port" => match args.next().map(|port| port.parse::<u16>()) {
                Some(Ok(_)) => {}
                _ => return Err(format!("--port needs a port number.\n\n{USAGE}")),
            },
            "--host" | "--auth-token" | "--public-url" | "--mode" | "--static-dir"
            | "--home-dir" | "--state-dir" | "--base-dir" | "--upstream-url" => {
                if args.next().is_none() {
                    return Err(format!("{arg} needs a value.\n\n{USAGE}"));
                }
            }
            _ => return Err(format!("Unknown argument: {arg}\n\n{USAGE}")),
        }
    }
    Ok(None)
}

#[cfg(test)]
mod args_tests {
    use super::check_args;

    fn check(args: &[&str]) -> Result<Option<String>, String> {
        check_args(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn only_known_arguments_start_a_server() {
        assert_eq!(check(&[]), Ok(None));
        let remote = ["--mode", "web", "--port", "0", "--home-dir", "--x", "--no-browser"];
        assert_eq!(check(&remote), Ok(None));
        let version = check(&["--no-browser", "--version"]).unwrap().unwrap();
        assert!(version.ends_with(env!("CARGO_PKG_VERSION")));
        assert!(check(&["-h"]).unwrap().unwrap().contains("--home-dir"));
        for refused in [&["--verison"][..], &["start"], &["--port"], &["--port", "x"]] {
            assert!(check(refused).is_err(), "{refused:?}");
        }
    }
}

impl ServerConfig {
    pub fn from_env_and_args() -> Self {
        let mut host = std::env::var("SAINT_RUST_SERVER_HOST")
            .or_else(|_| std::env::var("SAINT_HOST"))
            .unwrap_or_else(|_| "127.0.0.1".to_string());
        let mut port: u16 = std::env::var("SAINT_RUST_SERVER_PORT")
            .or_else(|_| std::env::var("SAINT_PORT"))
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3773);
        let mut auth_token = std::env::var("SAINT_AUTH_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let mut public_url = std::env::var("SAINT_PUBLIC_URL")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let mut allow_insecure_remote = std::env::var("SAINT_ALLOW_INSECURE_REMOTE")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let client_scoped = std::env::var("SAINT_CLIENT_SCOPED")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let mut no_browser = std::env::var("SAINT_NO_BROWSER")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let mut mode = std::env::var("SAINT_MODE").unwrap_or_else(|_| "web".to_string());
        let mut static_dir_override = std::env::var("SAINT_STATIC_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from);
        let mut upstream_url = std::env::var("SAINT_RUST_UPSTREAM_URL")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let mut home_dir_override: Option<PathBuf> = None;

        let args: Vec<String> = std::env::args().skip(1).collect();
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--host" => {
                    if let Some(v) = args.get(i + 1) {
                        host = v.clone();
                        i += 1;
                    }
                }
                "--port" => {
                    if let Some(v) = args.get(i + 1).and_then(|s| s.parse().ok()) {
                        port = v;
                        i += 1;
                    }
                }
                "--auth-token" => {
                    if let Some(v) = args.get(i + 1) {
                        auth_token = Some(v.clone()).filter(|s| !s.trim().is_empty());
                        i += 1;
                    }
                }
                "--public-url" => {
                    if let Some(v) = args.get(i + 1) {
                        public_url = Some(v.clone()).filter(|s| !s.trim().is_empty());
                        i += 1;
                    }
                }
                "--mode" => {
                    if let Some(v) = args.get(i + 1) {
                        mode = v.clone();
                        i += 1;
                    }
                }
                "--static-dir" => {
                    if let Some(v) = args.get(i + 1) {
                        static_dir_override = Some(PathBuf::from(v));
                        i += 1;
                    }
                }
                "--home-dir" | "--state-dir" | "--base-dir" => {
                    if let Some(v) = args.get(i + 1) {
                        home_dir_override = Some(PathBuf::from(v));
                        i += 1;
                    }
                }
                "--upstream-url" => {
                    if let Some(v) = args.get(i + 1) {
                        upstream_url = Some(v.clone()).filter(|s| !s.trim().is_empty());
                        i += 1;
                    }
                }
                "--allow-insecure-remote" => allow_insecure_remote = true,
                "--no-browser" => no_browser = true,
                _ => {}
            }
            i += 1;
        }

        let user_home = saint_providers::generic_cli::resolve_user_home();
        let base_dir = home_dir_override
            .or_else(|| {
                std::env::var("SAINT_HOME")
                    .or_else(|_| std::env::var("SAINT_BASE_DIR"))
                    .or_else(|_| std::env::var("SAINT_STATE_DIR"))
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| user_home.join(".saint"));
        let state_dir = base_dir.join("userdata");
        let db_path = std::env::var("SAINT_RUST_DB_PATH")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| state_dir.join("state.sqlite"));
        let settings_path = state_dir.join("settings.json");
        let keybindings_path = state_dir.join("keybindings.json");
        let attachments_dir = state_dir.join("attachments");
        let worktrees_dir = base_dir.join("worktrees");
        let logs_dir = state_dir.join("logs");

        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let static_dir = static_dir_override.unwrap_or_else(|| {
            let candidates = [
                cwd.join("apps/web/dist"),
                cwd.join("../web/dist"),
                std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.join("web")))
                    .unwrap_or_else(|| cwd.join("apps/web/dist")),
            ];
            candidates
                .into_iter()
                .find(|p| p.join("index.html").is_file())
                .unwrap_or_else(|| cwd.join("apps/web/dist"))
        });

        // Workspace roots follow the OS user home, never SAINT_HOME: the desktop app and the dev
        // runner always set SAINT_HOME, and stored project rows (TS-era included) live under
        // ~/Documents/Saint. Matches TS `resolveDefault*WorkspaceRoot`.
        let (chat_workspace_root, groups_workspace_root, studio_workspace_root) =
            default_workspace_roots(&user_home);

        Self {
            host,
            port,
            base_dir,
            state_dir,
            db_path,
            settings_path,
            keybindings_path,
            attachments_dir,
            worktrees_dir,
            logs_dir,
            static_dir,
            cwd,
            home_dir: user_home,
            chat_workspace_root,
            groups_workspace_root,
            studio_workspace_root,
            auth_token,
            public_url,
            allow_insecure_remote,
            client_scoped,
            no_browser,
            mode,
            upstream_url,
            server_instance_id: Uuid::new_v4().to_string(),
            server_build: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    pub fn is_loopback(&self) -> bool {
        is_loopback_host(&self.host)
    }

    /// Pictures that were pasted or dropped into a terminal.
    pub fn terminal_images_dir(&self) -> PathBuf {
        self.state_dir.join("terminal-images")
    }

    pub fn requires_auth(&self) -> bool {
        self.auth_token.is_some() || self.public_url.is_some() || !self.is_loopback()
    }

    pub fn ensure_dirs(&self) {
        for dir in [
            &self.base_dir,
            &self.state_dir,
            &self.attachments_dir,
            &self.worktrees_dir,
            &self.logs_dir,
        ] {
            let _ = std::fs::create_dir_all(dir);
        }
    }
}

/// Chat, Groups and Studio workspace roots under `<home>/Documents/Saint`.
fn default_workspace_roots(user_home: &std::path::Path) -> (PathBuf, PathBuf, PathBuf) {
    let chat = user_home.join("Documents").join("Saint");
    (chat.clone(), chat.join("Groups"), chat.join("Studio"))
}

pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim().trim_matches(['[', ']']);
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    // Only a literal loopback IP is trusted. A hostname such as "127.evil.example"
    // parses as no IP and must be rejected: it could resolve anywhere (DNS rebinding).
    trimmed
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

pub fn is_wildcard_host(host: &str) -> bool {
    let trimmed = host.trim().trim_matches(['[', ']']);
    matches!(trimmed, "0.0.0.0" | "::" | "")
}

#[cfg(test)]
mod workspace_root_tests {
    use super::default_workspace_roots;
    use std::path::Path;

    #[test]
    fn workspace_roots_live_under_documents_saint() {
        let home = Path::new("/home/someone");
        let (chat, groups, studio) = default_workspace_roots(home);
        assert_eq!(chat, home.join("Documents").join("Saint"));
        assert_eq!(groups, home.join("Documents").join("Saint").join("Groups"));
        assert_eq!(studio, home.join("Documents").join("Saint").join("Studio"));
    }
}
