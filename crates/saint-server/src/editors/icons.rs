//! The icon of an installed editor (TypeScript `editorAppIcons.ts`). The web app draws its own
//! icon when there is none.
use super::{has_windows_store_vscode, Editor, EDITORS};
use crate::{bounded_command, rpc::Scratch};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

/// An icon is drawn at about 14 px; this stays sharp on every screen.
const ICON_SIZE: i64 = 128;
const MAX_ICON_BYTES: u64 = 2 * 1024 * 1024;
const MAX_FILES: usize = 1_500;
const CONVERT_LIMIT: Duration = Duration::from_secs(10);
/// A newly installed editor shows its icon after this long.
const KEEP: Duration = Duration::from_secs(5 * 60);

#[derive(Clone)]
pub(crate) struct Icon {
    pub content_type: &'static str,
    pub bytes: axum::body::Bytes,
}

pub(crate) async fn find(id: &str, home: &Path) -> Option<Icon> {
    type Known = HashMap<&'static str, (Instant, Option<Icon>)>;
    static KNOWN: Mutex<Option<Known>> = Mutex::const_new(None);
    let editor = EDITORS.iter().find(|editor| editor.id == id)?;
    let mut known = KNOWN.lock().await;
    let known = known.get_or_insert_with(HashMap::new);
    if let Some((_, icon)) = known.get(id).filter(|(at, _)| at.elapsed() < KEEP) {
        return icon.clone();
    }
    let icon = installed(editor, home).await;
    known.insert(editor.id, (Instant::now(), icon.clone()));
    icon
}

async fn installed(editor: &'static Editor, home: &Path) -> Option<Icon> {
    if cfg!(target_os = "macos") {
        return from_mac_app(&editor.mac_bundle()?).await;
    }
    if cfg!(windows) {
        return from_windows(editor).await;
    }
    let home = home.to_path_buf();
    let found = tokio::task::spawn_blocking(move || {
        let name = |key: &str| std::env::var(key).ok();
        let folders = data_folders(&home, name("XDG_DATA_HOME"), name("XDG_DATA_DIRS"));
        read(&linux_icon(editor, &folders)?)
    });
    found.await.ok()?
}

fn read(path: &Path) -> Option<Icon> {
    let content_type = match path.extension()?.to_str()? {
        "svg" => "image/svg+xml",
        "png" => "image/png",
        _ => return None,
    };
    let size = std::fs::metadata(path).ok()?.len();
    if size == 0 || size > MAX_ICON_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?.into();
    Some(Icon {
        content_type,
        bytes,
    })
}

/// Runs a program and returns what it printed when it succeeds.
async fn printed(program: &str, args: &[&str]) -> Option<String> {
    let mut command = crate::rpc::projects_and_git::no_window_cmd(program);
    command.args(args);
    let limit = tokio::time::sleep(CONVERT_LIMIT);
    let done = bounded_command::run(command, limit, 64 * 1024).await.ok()?;
    (done.code == Some(0)).then(|| done.stdout.trim().to_owned())
}

// ---------------------------------------------------------------------------
// Linux
// ---------------------------------------------------------------------------

fn data_folders(home: &Path, own: Option<String>, shared: Option<String>) -> Vec<PathBuf> {
    let own = own.filter(|path| !path.trim().is_empty());
    let own = own.map_or(home.join(".local/share"), PathBuf::from);
    let shared = shared.filter(|paths| !paths.trim().is_empty());
    let shared = shared.unwrap_or_else(|| "/usr/local/share:/usr/share".to_owned());
    let mut folders = vec![own.clone(), own.join("flatpak/exports/share")];
    folders.extend(
        shared
            .split(':')
            .filter(|p| !p.is_empty())
            .map(PathBuf::from),
    );
    folders.push("/var/lib/flatpak/exports/share".into());
    folders.push("/var/lib/snapd/desktop".into());
    folders
}

struct DesktopEntry {
    /// The names the app goes by, only letters and digits.
    names: Vec<String>,
    /// The programs its command line mentions.
    programs: Vec<String>,
    icon: String,
}

fn plain(name: &str) -> String {
    let name = name.chars().filter(|ch| ch.is_ascii_alphanumeric());
    name.collect::<String>().to_lowercase()
}

fn desktop_entry(path: &Path) -> Option<DesktopEntry> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut entry = DesktopEntry {
        names: vec![plain(path.file_stem()?.to_str()?)],
        programs: Vec::new(),
        icon: String::new(),
    };
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "Name" | "StartupWMClass" => entry.names.push(plain(value)),
            "Exec" => {
                let words = value.split_whitespace().map(|word| word.trim_matches('"'));
                let programs = words.filter_map(|word| word.rsplit('/').next());
                entry.programs.extend(programs.map(str::to_owned));
            }
            "Icon" if entry.icon.is_empty() => entry.icon = value.trim().to_owned(),
            _ => {}
        }
    }
    (!entry.icon.is_empty()).then_some(entry)
}

fn linux_icon(editor: &Editor, folders: &[PathBuf]) -> Option<PathBuf> {
    let files = folders
        .iter()
        .filter_map(|folder| std::fs::read_dir(folder.join("applications")).ok())
        .flatten()
        .flatten()
        .map(|file| file.path())
        .filter(|path| path.extension().is_some_and(|end| end == "desktop"));
    let entries: Vec<DesktopEntry> = files
        .take(MAX_FILES)
        .filter_map(|p| desktop_entry(&p))
        .collect();
    // The command Saint opens the editor with comes first.
    let commands = editor
        .command()
        .into_iter()
        .chain(editor.commands.iter().copied());
    let by_program = commands
        .filter_map(|command| {
            let runs = |entry: &&DesktopEntry| entry.programs.iter().any(|name| name == command);
            entries.iter().find(runs)
        })
        .next();
    let names: Vec<String> = editor
        .mac_apps
        .iter()
        .chain([&editor.id])
        .map(|n| plain(n))
        .collect();
    let by_name = || {
        let mut found = entries.iter();
        found.find(|entry| entry.names.iter().any(|name| names.contains(name)))
    };
    let icon = &by_program.or_else(by_name)?.icon;
    if Path::new(icon).is_absolute() {
        return Path::new(icon).is_file().then(|| icon.into());
    }
    if icon.contains('/') {
        return None;
    }
    folders.iter().find_map(|folder| themed_icon(folder, icon))
}

/// The best file for an icon name in `icons` and `pixmaps` of a data folder.
fn themed_icon(folder: &Path, name: &str) -> Option<PathBuf> {
    let listed = |path: &Path| {
        let entries = std::fs::read_dir(path).into_iter().flatten().flatten();
        let mut paths: Vec<PathBuf> = entries.map(|entry| entry.path()).collect();
        paths.sort();
        paths
    };
    // Every theme falls back on `hicolor`, so apps install there.
    let mut themes = listed(&folder.join("icons"));
    themes.sort_by_key(|theme| !theme.ends_with("hicolor"));
    let file = |folder: &Path, end: &str| {
        Some(folder.join(format!("{name}.{end}"))).filter(|p| p.is_file())
    };
    for theme in themes {
        let mut best: Option<(i64, PathBuf)> = None;
        for size in listed(&theme) {
            let label = size
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let pixels = label
                .split(['x', '@'])
                .next()
                .and_then(|n| n.parse::<i64>().ok());
            let png = file(&size.join("apps"), "png").zip(pixels);
            // One that is too small looks worse than one that is too large.
            let png = png.map(|(path, px)| {
                (
                    if px < ICON_SIZE {
                        (ICON_SIZE - px) * 10
                    } else {
                        px - ICON_SIZE
                    },
                    path,
                )
            });
            let svg = file(&size.join("apps"), "svg").map(|path| (ICON_SIZE, path));
            for (score, path) in [png, svg].into_iter().flatten() {
                if best.as_ref().map_or(true, |(known, _)| score < *known) {
                    best = Some((score, path));
                }
            }
        }
        if let Some((_, path)) = best {
            return Some(path);
        }
    }
    let loose = [folder.join("icons"), folder.join("pixmaps")];
    loose
        .iter()
        .find_map(|folder| file(folder, "png").or_else(|| file(folder, "svg")))
}

// ---------------------------------------------------------------------------
// macOS and Windows
// ---------------------------------------------------------------------------

async fn from_mac_app(bundle: &Path) -> Option<Icon> {
    let info = bundle.join("Contents/Info.plist");
    let named = [
        "-extract",
        "CFBundleIconFile",
        "raw",
        "-o",
        "-",
        info.to_str()?,
    ];
    let named = printed("plutil", &named)
        .await
        .filter(|name| !name.is_empty());
    let resources = bundle.join("Contents/Resources");
    let named = named.map(|name| resources.join(name)).and_then(|path| {
        let path = if path.extension().is_some() {
            path
        } else {
            path.with_extension("icns")
        };
        path.is_file().then_some(path)
    });
    let any = || {
        let files = std::fs::read_dir(&resources)
            .ok()?
            .flatten()
            .map(|file| file.path());
        files
            .into_iter()
            .find(|path| path.extension().is_some_and(|end| end == "icns"))
    };
    let source = named.or_else(any)?;
    let scratch = Scratch::create("editor-icon").ok()?;
    let out = scratch.0.join("icon.png");
    let size = ICON_SIZE.to_string();
    let args = [
        "-s",
        "format",
        "png",
        "-Z",
        &size,
        source.to_str()?,
        "--out",
        out.to_str()?,
    ];
    printed("sips", &args).await?;
    read(&out)
}

/// The program behind a launcher such as `resources\app\bin\cursor.cmd`.
fn windows_program(launcher: &Path) -> Option<PathBuf> {
    let is_program = launcher
        .extension()
        .is_some_and(|end| end.eq_ignore_ascii_case("exe"));
    if is_program {
        return Some(launcher.to_path_buf());
    }
    let name = Path::new(launcher.file_stem()?).with_extension("exe");
    let folders = launcher.ancestors().skip(1).take(4);
    folders
        .map(|folder| folder.join(&name))
        .find(|path| path.is_file())
}

async fn from_windows(editor: &Editor) -> Option<Icon> {
    let launcher = editor
        .command()
        .and_then(saint_providers::generic_cli::resolve_binary_path);
    let program = match launcher.as_deref().and_then(windows_program) {
        Some(path) => format!("'{}'", path.to_str()?.replace('\'', "''")),
        None if editor.id == "vscode" && has_windows_store_vscode() => {
            "(Join-Path (Get-AppxPackage -Name Microsoft.VisualStudioCode).InstallLocation 'Code.exe')".to_owned()
        }
        None => return None,
    };
    let scratch = Scratch::create("editor-icon").ok()?;
    let out = scratch.0.join("icon.png");
    let saved = out.to_str()?.replace('\'', "''");
    let script = format!(
        "$ErrorActionPreference = 'Stop'; Add-Type -AssemblyName System.Drawing; \
         $icon = [System.Drawing.Icon]::ExtractAssociatedIcon({program}); \
         if ($null -eq $icon) {{ exit 2 }}; \
         $icon.ToBitmap().Save('{saved}', [System.Drawing.Imaging.ImageFormat]::Png)"
    );
    printed("powershell.exe", &["-NoProfile", "-Command", &script]).await?;
    read(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn an_installed_app_gives_the_editor_its_icon() {
        let scratch = Scratch::create("editor-icon-test").unwrap();
        let root = &scratch.0;
        write(
            root,
            "applications/a.desktop",
            "[Desktop Entry]\nName=Barcode\nExec=/opt/barcode %U\nIcon=barcode\n",
        );
        write(root, "applications/code.desktop", "[Desktop Entry]\nName=Visual Studio Code\nExec=/usr/share/code/code %F\nIcon=vscode\n[Desktop Action new]\nIcon=other\n");
        write(
            root,
            "applications/dev.zed.Zed.desktop",
            "[Desktop Entry]\nName=Zed\nExec=flatpak run dev.zed.Zed\nIcon=/nowhere.png\n",
        );
        for (size, name) in [
            ("16x16", "vscode.png"),
            ("256x256", "vscode.png"),
            ("scalable", "vscode.svg"),
        ] {
            write(root, &format!("icons/hicolor/{size}/apps/{name}"), size);
        }
        write(root, "icons/Other/128x128/apps/vscode.png", "theme");
        let icon = |id: &str| {
            let editor = EDITORS.iter().find(|editor| editor.id == id).unwrap();
            linux_icon(editor, std::slice::from_ref(root))
        };
        assert_eq!(
            icon("vscode"),
            Some(root.join("icons/hicolor/256x256/apps/vscode.png")).or(None)
        );
        assert_eq!(icon("zed"), None);
        assert_eq!(icon("cursor"), None);
        let shown = read(&icon("vscode").unwrap()).unwrap();
        assert_eq!(
            (shown.content_type, &shown.bytes[..]),
            ("image/png", &b"256x256"[..])
        );
    }

    #[test]
    fn a_windows_launcher_leads_to_its_program() {
        let scratch = Scratch::create("editor-icon-test").unwrap();
        write(&scratch.0, "app/cursor.exe", "");
        write(&scratch.0, "app/resources/app/bin/cursor.cmd", "");
        let found = windows_program(&scratch.0.join("app/resources/app/bin/cursor.cmd"));
        assert_eq!(found, Some(scratch.0.join("app/cursor.exe")));
        assert_eq!(windows_program(Path::new("/x/none.cmd")), None);
    }
}
