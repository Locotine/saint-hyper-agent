// FILE: cua_host/linux_apps.rs
// Purpose: Opens an installed Linux app by its name, so that an agent can read its windows.
// Layer: Desktop Computer-Use host.
//
// Only what the desktop's own menu offers can be opened, without arguments. Apps built on
// Chromium stay silent towards the accessibility service unless they are told at their start, so
// they are opened with that switched on.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use gtk::gio::prelude::AppInfoExt;
use gtk::{gio, glib};
use serde_json::{json, Value};

use super::admission::Refusal;

const MAX_NAMED: usize = 12;
const CHROMIUM_SWITCH: &str = "--force-renderer-accessibility";
/// Files that lie beside every Chromium and Electron program.
const CHROMIUM_FILES: [&str; 2] = ["chrome_100_percent.pak", "chrome_crashpad_handler"];

struct Entry {
    id: String,
    name: String,
    command: String,
    in_terminal: bool,
    /// It is a terminal, or runs commands like one.
    is_terminal: bool,
}

/// The menu's own word for a terminal, or a program known to be one.
fn is_terminal(categories: &str, command: &str) -> bool {
    categories
        .split(';')
        .any(|category| category == "TerminalEmulator")
        || arguments(command).is_some_and(|words| {
            let program = Path::new(&words[0]).file_name();
            program.is_some_and(|name| super::linux_access::is_terminal(&name.to_string_lossy()))
        })
}

fn installed() -> Vec<Entry> {
    let mut entries: Vec<Entry> = gio::AppInfo::all()
        .into_iter()
        .filter(|app| app.should_show())
        .filter_map(|app| {
            let id = app.id()?.to_string();
            let desktop = gio::DesktopAppInfo::new(&id);
            let command = app.commandline()?.to_string_lossy().into_owned();
            let categories = desktop.as_ref().and_then(|desktop| desktop.categories());
            Some(Entry {
                is_terminal: is_terminal(categories.as_deref().unwrap_or_default(), &command),
                command,
                name: app.display_name().to_string(),
                in_terminal: desktop.is_some_and(|desktop| desktop.boolean("Terminal")),
                id,
            })
        })
        .collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    entries
}

/// The one app that is meant, or the names an agent can choose from.
fn choose<'a>(entries: &'a [Entry], wanted: &str) -> Result<&'a Entry, Refusal> {
    let wanted = wanted.trim().to_lowercase();
    let id = |entry: &Entry| entry.id.trim_end_matches(".desktop").to_lowercase();
    let by_id = entries
        .iter()
        .find(|entry| id(entry) == wanted.trim_end_matches(".desktop") && !wanted.is_empty());
    if let Some(entry) = by_id {
        return Ok(entry);
    }
    let same: Vec<&Entry> = entries
        .iter()
        .filter(|e| e.name.to_lowercase() == wanted)
        .collect();
    let words: Vec<&str> = wanted.split_whitespace().collect();
    let holds = |entry: &Entry, word: &str| {
        entry.name.to_lowercase().contains(word) || id(entry).contains(word)
    };
    let all_words =
        |entry: &&Entry| !words.is_empty() && words.iter().all(|word| holds(entry, word));
    let found: Vec<&Entry> = if same.is_empty() {
        entries.iter().filter(all_words).collect()
    } else {
        same
    };
    if let [entry] = found[..] {
        return Ok(entry);
    }
    let (code, problem) = if found.is_empty() {
        ("app_not_found", "No installed app has this name.")
    } else {
        ("ambiguous_app", "Several installed apps match this name.")
    };
    let near: Vec<&Entry> = if found.is_empty() {
        let any = |entry: &&Entry| {
            words
                .iter()
                .any(|word| word.len() > 2 && holds(entry, word))
        };
        entries.iter().filter(any).collect()
    } else {
        found
    };
    let near: Vec<String> = near
        .iter()
        .take(MAX_NAMED)
        .map(|entry| format!("{} ({})", entry.name, entry.id))
        .collect();
    let choice = if near.is_empty() {
        String::new()
    } else {
        format!(" Name one of these by its id: {}.", near.join(", "))
    };
    Err(Refusal::new(
        code,
        &format!("{problem}{choice} Nothing was opened."),
    ))
}

/// The program and its arguments, without the places where files would go.
fn arguments(command: &str) -> Option<Vec<OsString>> {
    let words = glib::shell_parse_argv(command).ok()?;
    let words = words.into_iter().filter_map(|word| {
        let Some(text) = word.to_str() else {
            return Some(word);
        };
        match text {
            // A file, an address, an icon or a name the menu would fill in.
            "%f" | "%F" | "%u" | "%U" | "%i" | "%c" | "%k" | "%d" | "%D" | "%n" | "%N" | "%v"
            | "%m" => None,
            _ => Some(text.replace("%%", "%").into()),
        }
    });
    let mut words: Vec<OsString> = words.collect();
    // Flatpak marks where the files would go; the marks mean nothing without one.
    words.retain(|word| word != "@@" && word != "@@u");
    (!words.is_empty()).then_some(words)
}

fn program_path(program: &Path, path: Option<&OsString>) -> Option<PathBuf> {
    let found = if program.is_absolute() {
        program.to_path_buf()
    } else {
        std::env::split_paths(path?)
            .map(|dir| dir.join(program))
            .find(|file| file.is_file())?
    };
    found.canonicalize().ok()
}

fn is_chromium(program: &Path) -> bool {
    let named = program.file_name().and_then(|name| name.to_str());
    // Distributions start theirs with a script in another folder.
    let named = named.is_some_and(|name| matches!(name, "chromium" | "chromium-browser"));
    // VS Code keeps its script one folder below the program.
    named
        || program
            .ancestors()
            .skip(1)
            .take(2)
            .any(|dir| CHROMIUM_FILES.iter().any(|file| dir.join(file).is_file()))
}

/// What the app must not inherit: Saint's own secrets and, from an AppImage, the libraries and
/// folders that exist only for Saint.
fn cleaned(name: &str, value: &OsString, mount: Option<&Path>) -> Option<OsString> {
    if name.starts_with("SAINT_")
        || name.starts_with("CUA_DRIVER_")
        || name == "WEBKIT_A11Y_BUS_ADDRESS"
    {
        return None;
    }
    let Some(mount) = mount else {
        return Some(value.clone());
    };
    if matches!(
        name,
        "APPDIR" | "APPIMAGE" | "ARGV0" | "OWD" | "GDK_BACKEND" | "GTK_THEME"
    ) {
        return None;
    }
    if !value.to_string_lossy().contains(&*mount.to_string_lossy()) {
        return Some(value.clone());
    }
    let kept = std::env::split_paths(value).filter(|part| !part.starts_with(mount));
    let kept = std::env::join_paths(kept).ok()?;
    (!kept.is_empty()).then_some(kept)
}

/// Starts the program as nobody's child: closing Saint must not close it, and it must not count
/// as a part of Saint.
fn start(words: &[OsString]) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    let mount = std::env::var_os("APPDIR").map(PathBuf::from);
    let mut command = std::process::Command::new(&words[0]);
    command.args(&words[1..]).env_clear();
    for (name, value) in std::env::vars_os() {
        if let Some(value) = cleaned(&name.to_string_lossy(), &value, mount.as_deref()) {
            command.env(name, value);
        }
    }
    crate::clear_injected_linux_webkit_env(&mut command);
    // Chromium and Qt look at these when they cannot tell that somebody reads their controls.
    command
        .env("ACCESSIBILITY_ENABLED", "1")
        .env("QT_LINUX_ACCESSIBILITY_ALWAYS_ON", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some(home) = dirs::home_dir() {
        command.current_dir(home);
    }
    // SAFETY: setsid, fork and _exit are async-signal-safe and run in the forked child only. A
    // failed exec of the second child is still reported through the pipe it inherited.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            match libc::fork() {
                -1 => Err(std::io::Error::last_os_error()),
                0 => Ok(()),
                _ => libc::_exit(0),
            }
        });
    }
    command.spawn()?.wait().map(|_| ())
}

fn open(wanted: &str) -> Result<Value, Refusal> {
    let entries = installed();
    let entry = choose(&entries, wanted)?;
    let broken = |detail: &str| {
        let text = format!(
            "{} could not be opened: {detail}. Nothing was opened.",
            entry.name
        );
        Refusal::new("app_launch_failed", &text)
    };
    if entry.is_terminal {
        return Err(super::linux_access::terminal());
    }
    if entry.in_terminal {
        return Err(broken("it runs in a terminal and has no window of its own"));
    }
    let mut words = arguments(&entry.command).ok_or_else(|| broken("its menu entry is invalid"))?;
    let program = program_path(Path::new(&words[0]), std::env::var_os("PATH").as_ref())
        .ok_or_else(|| broken("its program is missing"))?;
    let own = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.canonicalize().ok());
    if own.as_ref() == Some(&program) {
        return Err(Refusal::new(
            "protected_window",
            "Saint's own windows are the user's. Nothing was opened.",
        ));
    }
    let chromium = is_chromium(&program);
    if chromium {
        words.push(CHROMIUM_SWITCH.into());
    }
    start(&words).map_err(|error| broken(&error.to_string()))?;
    Ok(json!({
        "effect": "dispatched-unknown",
        "app": entry.name,
        "app_id": entry.id,
        "chromium": chromium,
    }))
}

pub(super) async fn launch(wanted: String) -> Result<Value, Refusal> {
    tokio::task::spawn_blocking(move || open(&wanted))
        .await
        .unwrap_or_else(|error| {
            Err(Refusal::new(
                "app_launch_failed",
                &format!("The app could not be opened: {error}"),
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, name: &str) -> Entry {
        Entry {
            id: id.into(),
            name: name.into(),
            command: String::new(),
            in_terminal: false,
            is_terminal: false,
        }
    }

    #[test]
    fn a_terminal_is_known_by_its_category_or_its_program() {
        assert!(is_terminal("Qt;System;TerminalEmulator;", "/opt/new-one"));
        assert!(is_terminal("", "/usr/bin/konsole --new-tab %u"));
        assert!(!is_terminal("Qt;KDE;TextEditor;", "kate -b %U"));
    }

    #[test]
    fn an_app_is_found_by_its_id_its_name_or_a_clear_part_of_it() {
        let all = [
            entry("org.kde.kate.desktop", "Kate"),
            entry("org.kde.kwrite.desktop", "KWrite"),
            entry("google-chrome.desktop", "Google Chrome"),
            entry("chrome-notes.desktop", "Notes"),
        ];
        let id = |wanted: &str| {
            choose(&all, wanted)
                .map(|e| e.id.as_str())
                .map_err(|r| r.code)
        };
        assert_eq!(id("kate"), Ok("org.kde.kate.desktop"));
        assert_eq!(id("ORG.kde.kwrite"), Ok("org.kde.kwrite.desktop"));
        assert_eq!(id("google"), Ok("google-chrome.desktop"));
        assert_eq!(id("chrome"), Err("ambiguous_app"));
        assert_eq!(id("firefox"), Err("app_not_found"));
        assert_eq!(id(" "), Err("app_not_found"));
        let refusal = choose(&all, "chrome").err().unwrap();
        assert!(refusal.message.contains("Notes (chrome-notes.desktop)"));
    }

    #[test]
    fn a_menu_command_loses_only_the_places_for_files() {
        let words = |command: &str| arguments(command).unwrap();
        assert_eq!(words("/opt/a/a --new %U"), ["/opt/a/a", "--new"]);
        assert_eq!(
            words(r#""/opt/my app/run" --at=100%%"#),
            ["/opt/my app/run", "--at=100%"]
        );
        assert_eq!(
            words("flatpak run --file-forwarding org.a.B @@u %U @@"),
            ["flatpak", "run", "--file-forwarding", "org.a.B"]
        );
        assert!(arguments("%f").is_none());
        assert!(arguments("a 'b").is_none());
    }

    #[test]
    fn chromium_is_known_by_the_files_beside_it() {
        let dir = std::env::temp_dir().join(format!("saint-apps-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("chrome_100_percent.pak"), "").unwrap();
        assert!(is_chromium(&dir.join("bin/code")));
        assert!(is_chromium(&dir.join("app")));
        assert!(!is_chromium(&dir.join("bin/deep/er/app")));
        assert!(is_chromium(Path::new("/usr/bin/chromium")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_opened_app_inherits_no_secret_and_nothing_of_the_app_image() {
        let mount = Path::new("/tmp/.mount_Saint1");
        let kept = |name: &str, value: &str| cleaned(name, &value.into(), Some(mount));
        assert_eq!(kept("SAINT_AUTH_TOKEN", "x"), None);
        assert_eq!(cleaned("SAINT_AUTH_TOKEN", &"x".into(), None), None);
        assert_eq!(kept("LD_LIBRARY_PATH", "/tmp/.mount_Saint1/usr/lib"), None);
        assert_eq!(
            kept("PATH", "/tmp/.mount_Saint1/usr/bin:/usr/bin"),
            Some("/usr/bin".into())
        );
        assert_eq!(kept("LANG", "vi_VN.UTF-8"), Some("vi_VN.UTF-8".into()));
        assert_eq!(
            cleaned("GTK_THEME", &"Dark".into(), None),
            Some("Dark".into())
        );
    }
}
