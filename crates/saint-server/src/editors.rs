//! The editors, terminals and file manager Saint can open a folder or file in
//! (TypeScript `open.ts`, `editorAppDiscovery.ts`).
pub(crate) mod icons;

use crate::{provider_runtime::build_spawn_command, rpc_ws::RpcError};
use saint_providers::generic_cli::resolve_binary_path;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
};

#[derive(Clone, Copy, PartialEq)]
enum Style {
    Path,
    /// `--goto file:line:column`
    Goto,
    /// `--line n --column n file`
    LineColumn,
    /// A terminal, opened in the folder.
    Terminal,
}
use Style::{Goto, LineColumn, Path as Plain, Terminal};

struct Editor {
    id: &'static str,
    commands: &'static [&'static str],
    mac_apps: &'static [&'static str],
    style: Style,
}

const fn editor(
    id: &'static str,
    commands: &'static [&'static str],
    mac_apps: &'static [&'static str],
    style: Style,
) -> Editor {
    Editor {
        id,
        commands,
        mac_apps,
        style,
    }
}

/// `EDITORS` of `packages/contracts/src/editor.ts`, without the two that have no command.
const EDITORS: &[Editor] = &[
    editor("cursor", &["cursor"], &["Cursor"], Goto),
    editor("trae", &["trae"], &["Trae"], Goto),
    editor("vscode", &["code"], &["Visual Studio Code"], Goto),
    editor(
        "vscode-insiders",
        &["code-insiders"],
        &["Visual Studio Code - Insiders"],
        Goto,
    ),
    editor("vscodium", &["codium"], &["VSCodium"], Goto),
    editor("zed", &["zed", "zeditor"], &["Zed"], Plain),
    editor("windsurf", &["windsurf"], &["Windsurf"], Goto),
    editor("sublime", &["subl"], &["Sublime Text"], Plain),
    editor("antigravity", &["agy"], &["Antigravity"], Goto),
    editor("ghostty", &["ghostty"], &["Ghostty"], Terminal),
    editor("muxy", &["muxy"], &["Muxy"], Terminal),
    editor(
        "terminal",
        &[
            "wt",
            "gnome-terminal",
            "kgx",
            "konsole",
            "xfce4-terminal",
            "tilix",
            "terminator",
            "x-terminal-emulator",
            "kitty",
            "alacritty",
            "wezterm",
            "cmd",
            "powershell",
            "pwsh",
        ],
        &["Terminal"],
        Terminal,
    ),
    editor("iterm", &["iterm2"], &["iTerm"], Terminal),
    editor("warp", &["warp"], &["Warp"], Terminal),
    editor("xcode", &["xed"], &["Xcode"], Plain),
    editor(
        "idea",
        &["idea", "idea64", "idea.sh", "intellij-idea"],
        &[
            "IntelliJ IDEA",
            "IntelliJ IDEA Ultimate",
            "IntelliJ IDEA Community Edition",
            "IntelliJ IDEA CE",
        ],
        LineColumn,
    ),
    editor(
        "webstorm",
        &["webstorm", "wstorm", "webstorm64", "webstorm.sh"],
        &["WebStorm"],
        LineColumn,
    ),
    editor(
        "pycharm",
        &[
            "pycharm",
            "charm",
            "pycharm64",
            "pycharm.sh",
            "pycharm-professional",
        ],
        &["PyCharm", "PyCharm Professional", "PyCharm CE"],
        LineColumn,
    ),
    editor(
        "phpstorm",
        &["phpstorm", "pstorm", "phpstorm64", "phpstorm.sh"],
        &["PhpStorm"],
        LineColumn,
    ),
    editor(
        "goland",
        &["goland", "goland64", "goland.sh"],
        &["GoLand"],
        LineColumn,
    ),
    editor(
        "clion",
        &["clion", "clion64", "clion.sh"],
        &["CLion"],
        LineColumn,
    ),
    editor(
        "rider",
        &["rider", "rider64", "rider.sh"],
        &["Rider"],
        LineColumn,
    ),
    editor(
        "rubymine",
        &["rubymine", "mine", "rubymine64", "rubymine.sh"],
        &["RubyMine"],
        LineColumn,
    ),
    editor(
        "datagrip",
        &["datagrip", "datagrip64", "datagrip.sh"],
        &["DataGrip"],
        LineColumn,
    ),
    editor(
        "rustrover",
        &["rustrover", "rustrover64", "rustrover.sh"],
        &["RustRover"],
        LineColumn,
    ),
    editor(
        "android-studio",
        &["studio", "android-studio", "studio.sh"],
        &["Android Studio"],
        LineColumn,
    ),
];

const FILE_MANAGER: &str = if cfg!(target_os = "macos") {
    "open"
} else if cfg!(windows) {
    "explorer"
} else {
    "xdg-open"
};

impl Editor {
    fn command(&self) -> Option<&'static str> {
        let found = |command: &&&str| resolve_binary_path(command).is_some();
        self.commands.iter().find(found).copied()
    }

    /// The installed app of this editor on macOS.
    fn mac_app(&self) -> Option<&'static str> {
        self.mac_install().map(|(app, _)| app)
    }

    fn mac_bundle(&self) -> Option<PathBuf> {
        self.mac_install().map(|(_, bundle)| bundle)
    }

    fn mac_install(&self) -> Option<(&'static str, PathBuf)> {
        if !cfg!(target_os = "macos") {
            return None;
        }
        let home = std::env::var("HOME").unwrap_or_default();
        let mut folders = vec![
            "/Applications".to_owned(),
            "/Applications/Utilities".to_owned(),
            "/Applications/JetBrains Toolbox".to_owned(),
            "/System/Applications".to_owned(),
            "/System/Applications/Utilities".to_owned(),
        ];
        if !home.trim().is_empty() {
            folders.push(format!("{home}/Applications"));
            folders.push(format!("{home}/Applications/JetBrains Toolbox"));
        }
        self.mac_apps.iter().find_map(|app| {
            let bundles = folders
                .iter()
                .map(|folder| Path::new(folder).join(format!("{app}.app")));
            let mut bundles = bundles.filter(|bundle| bundle.is_dir());
            bundles.next().map(|bundle| (*app, bundle))
        })
    }

    /// The scheme of the links that open this editor on Windows without its command.
    fn windows_scheme(&self) -> Option<&'static str> {
        (cfg!(windows) && matches!(self.id, "vscode" | "vscode-insiders")).then_some(self.id)
    }
}

/// The editors to offer on this computer, by id.
pub(crate) fn available() -> Vec<String> {
    let mut found: Vec<String> = EDITORS
        .iter()
        .filter(|editor| {
            editor.command().is_some()
                || editor.mac_app().is_some()
                || (editor.id == "vscode" && has_windows_store_vscode())
        })
        .map(|editor| editor.id.to_owned())
        .collect();
    if resolve_binary_path(FILE_MANAGER).is_some() {
        found.push("file-manager".to_owned());
    }
    found
}

/// VS Code from the Microsoft Store has no `code` command on PATH.
#[cfg(windows)]
fn has_windows_store_vscode() -> bool {
    use std::os::windows::process::CommandExt;
    let script =
        "$p = Get-AppxPackage -Name Microsoft.VisualStudioCode -ErrorAction SilentlyContinue | \
        Where-Object { $_.PackageFamilyName -ieq 'Microsoft.VisualStudioCode_8wekyb3d8bbwe' }; \
        if ($p) { exit 0 } else { exit 1 }";
    let child = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000)
        .spawn();
    let Ok(mut child) = child else {
        return false;
    };
    for _ in 0..30 {
        if let Ok(Some(status)) = child.try_wait() {
            return status.success();
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

#[cfg(not(windows))]
fn has_windows_store_vscode() -> bool {
    false
}

#[derive(Debug, Default, PartialEq)]
struct Launch {
    command: String,
    args: Vec<String>,
    cwd: Option<String>,
}

fn launch(command: &str, args: &[&str]) -> Launch {
    Launch {
        command: command.to_owned(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        cwd: None,
    }
}

/// `file:line` or `file:line:column`, taken apart.
fn position(target: &str) -> Option<(&str, &str, Option<&str>)> {
    let number = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let (rest, last) = target.rsplit_once(':').filter(|(_, last)| number(last))?;
    let (path, line, column) = match rest.rsplit_once(':').filter(|(_, line)| number(line)) {
        Some((path, line)) => (path, line, Some(last)),
        None => (rest, last, None),
    };
    (!path.is_empty()).then_some((path, line, column))
}

/// A terminal starts in a folder, also for `file:line:column`.
fn folder_of(target: &str) -> String {
    let path = position(target).map_or(target, |(path, ..)| path);
    let is_file = match std::fs::metadata(path) {
        Ok(found) => !found.is_dir(),
        Err(_) => Path::new(path).extension().is_some(),
    };
    let parent = Path::new(path).parent().filter(|_| is_file);
    parent.map_or(path.to_owned(), |parent| {
        parent.to_string_lossy().into_owned()
    })
}

fn with_command(editor: &Editor, command: &str, target: &str) -> Launch {
    match (editor.style, position(target)) {
        (Terminal, _) => in_terminal(command, &folder_of(target)),
        (Goto, Some(_)) => launch(command, &["--goto", target]),
        (LineColumn, Some((path, line, column))) => {
            let column = column.map(|column| ["--column", column]);
            let mut args = vec!["--line", line];
            args.extend(column.iter().flatten());
            args.push(path);
            launch(command, &args)
        }
        _ => launch(command, &[target]),
    }
}

fn in_terminal(command: &str, folder: &str) -> Launch {
    let flag = format!("--working-directory={folder}");
    match command {
        "wt" => launch(command, &["-d", folder]),
        // The folder is the process's own, so cmd never reads its name as a command.
        "cmd" => Launch {
            cwd: Some(folder.to_owned()),
            ..launch(command, &["/d", "/k"])
        },
        "powershell" | "pwsh" => {
            let folder = folder.replace('\'', "''");
            let enter = format!("Set-Location -LiteralPath '{folder}'");
            launch(command, &["-NoExit", "-Command", &enter])
        }
        "konsole" => launch(command, &["--workdir", folder]),
        "kitty" => launch(command, &["--directory", folder]),
        "wezterm" => launch(command, &["start", "--cwd", folder]),
        "muxy" => launch(command, &[folder]),
        _ => launch(command, &[&flag]),
    }
}

fn with_mac_app(editor: &Editor, app: &str, target: &str) -> Launch {
    match (editor.style, position(target)) {
        (Terminal, _) => launch("open", &["-a", app, &folder_of(target)]),
        (LineColumn, Some(_)) => {
            let editor_args = with_command(editor, "", target).args;
            // Without `-n`, an app that is already running gets no arguments.
            let mut args = vec!["-na", app, "--args"];
            args.extend(editor_args.iter().map(String::as_str));
            launch("open", &args)
        }
        _ => launch("open", &["-a", app, target]),
    }
}

/// `vscode://file/C:/a%20b:12`, for an editor whose command is not on PATH.
fn windows_link(scheme: &str, target: &str) -> Launch {
    let (path, at) = match position(target) {
        Some((path, line, None)) => (path, format!(":{line}")),
        Some((path, line, Some(column))) => (path, format!(":{line}:{column}")),
        None if Path::new(target).is_dir() => (target, "/".to_owned()),
        None => (target, String::new()),
    };
    let path = path.replace('\\', "/");
    let mut link = format!("{scheme}://file");
    // A network path starts with `//` already.
    if !path.starts_with("//") {
        link.push('/');
    }
    for byte in path.bytes() {
        match byte {
            b'/' | b':' | b'-' | b'_' | b'.' | b'~' | b'!' | b'*' | b'\'' | b'(' | b')' => {
                link.push(byte as char)
            }
            _ if byte.is_ascii_alphanumeric() => link.push(byte as char),
            _ => link.push_str(&format!("%{byte:02X}")),
        }
    }
    link.push_str(&at);
    launch("explorer", &[&link])
}

/// macOS opens an app like a double-click, so files and apps are shown in Finder instead.
fn in_file_manager(target: &str) -> Launch {
    let shown = Path::new(target);
    let is_app = shown.extension().is_some_and(|end| end == "app");
    match cfg!(target_os = "macos") && shown.exists() && (!shown.is_dir() || is_app) {
        true => launch(FILE_MANAGER, &["-R", target]),
        false => launch(FILE_MANAGER, &[target]),
    }
}

fn resolve(id: &str, target: &str) -> Result<Launch, String> {
    match id {
        "file-manager" => return Ok(in_file_manager(target)),
        // Each of these opens a file with the program the system has for it.
        "system-default" => return Ok(launch(FILE_MANAGER, &[target])),
        _ => {}
    }
    let editor = EDITORS
        .iter()
        .find(|editor| editor.id == id)
        .ok_or_else(|| format!("Unknown editor: {id}"))?;
    let is_terminal = editor.style == Terminal;
    let app = editor.mac_app();
    if let (Some(app), true) = (app, is_terminal) {
        return Ok(with_mac_app(editor, app, target));
    }
    if let Some(command) = editor.command() {
        return Ok(with_command(editor, command, target));
    }
    if let Some(scheme) = editor.windows_scheme() {
        return Ok(windows_link(scheme, target));
    }
    // `open -a` also finds an app outside the usual folders, and says when there is none.
    if cfg!(target_os = "macos") {
        return Ok(with_mac_app(
            editor,
            app.unwrap_or(editor.mac_apps[0]),
            target,
        ));
    }
    let missing = match id {
        "terminal" if cfg!(windows) => "cmd",
        "terminal" => "x-terminal-emulator",
        _ => editor.commands[0],
    };
    Err(format!("Editor command not found: {missing}"))
}

/// Opens `target`, a folder or `file:line:column`, in an editor that outlives the server.
pub(crate) fn open(id: &str, target: &str) -> Result<(), RpcError> {
    let failed = |message: String| RpcError::exception("Error", message);
    let launch = resolve(id, target).map_err(failed)?;
    let program = resolve_binary_path(&launch.command)
        .ok_or_else(|| failed(format!("Editor command not found: {}", launch.command)))?;
    start(program, &launch).map_err(|error| failed(format!("Could not start the editor: {error}")))
}

fn start(program: PathBuf, launch: &Launch) -> std::io::Result<()> {
    let mut command = build_spawn_command(&program);
    command
        .args(&launch.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(cwd) = &launch.cwd {
        command.current_dir(cwd);
    }
    #[cfg(unix)]
    command.process_group(0);
    // The server kills its own process tree on exit. A terminal needs a console to show.
    #[cfg(windows)]
    command.creation_flags(
        saint_providers::process_tree::detached_creation_flags()
            | match launch.command.as_str() {
                "cmd" | "powershell" | "pwsh" => 0x0000_0010,
                _ => 0x0800_0000,
            },
    );
    // Tokio collects the exit status of a dropped child.
    command.spawn().map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(id: &str) -> &'static Editor {
        EDITORS.iter().find(|editor| editor.id == id).unwrap()
    }

    #[test]
    fn knows_the_editors_of_the_contract() {
        let contract = include_str!("../../../packages/contracts/src/editor.ts");
        let ids: Vec<&str> = contract
            .split(" id: \"")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .collect();
        let known = EDITORS.iter().map(|editor| editor.id);
        let known: Vec<&str> = known.chain(["file-manager", "system-default"]).collect();
        assert_eq!(ids, known);
        for editor in EDITORS {
            for name in editor.commands.iter().chain(editor.mac_apps) {
                assert!(contract.contains(&format!("\"{name}\"")), "{name}");
            }
        }
    }

    #[test]
    fn a_running_mac_app_gets_the_file_too() {
        let args = |target: &str| with_mac_app(of("idea"), "IntelliJ IDEA", target).args;
        assert_eq!(args("/a/b.rs"), ["-a", "IntelliJ IDEA", "/a/b.rs"]);
        let at = args("/a/b.rs:3:7");
        assert_eq!(at[..3], ["-na", "IntelliJ IDEA", "--args"]);
        assert_eq!(at.last().unwrap(), "/a/b.rs");
    }

    #[test]
    fn each_editor_gets_the_place_its_own_way() {
        let args = |id: &str, target: &str| with_command(of(id), "x", target).args;
        assert_eq!(args("vscode", "/a/b.rs:3:7"), ["--goto", "/a/b.rs:3:7"]);
        assert_eq!(args("vscode", "/a"), ["/a"]);
        assert_eq!(args("zed", "/a/b.rs:3"), ["/a/b.rs:3"]);
        assert_eq!(
            args("idea", "/a/b.rs:3:7"),
            ["--line", "3", "--column", "7", "/a/b.rs"]
        );
        assert_eq!(args("idea", "/a/b.rs:3"), ["--line", "3", "/a/b.rs"]);
        assert_eq!(args("ghostty", "/a/b.rs:3"), ["--working-directory=/a"]);
        let folder = std::env::temp_dir().to_string_lossy().into_owned();
        let cmd = with_command(of("terminal"), "cmd", &folder);
        assert_eq!(cmd.cwd, Some(folder));
        assert_eq!(cmd.args, ["/d", "/k"]);
        let shell = with_command(of("terminal"), "pwsh", "/it's");
        assert_eq!(shell.args[2], "Set-Location -LiteralPath '/it''s'");
        let link = windows_link("vscode", "C:\\a b\\c.rs:3");
        assert_eq!(link.args, ["vscode://file/C:/a%20b/c.rs:3"]);
        let link = windows_link("vscode", "\\\\host\\share\\c.rs");
        assert_eq!(link.args, ["vscode://file//host/share/c.rs"]);
    }

    #[test]
    fn a_missing_editor_is_an_error() {
        let error = open("none", "/").unwrap_err();
        assert_eq!(error.message, "Unknown editor: none");
    }
}
