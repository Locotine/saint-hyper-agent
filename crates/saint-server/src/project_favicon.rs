//! The image a project shows in the sidebar (TypeScript `ProjectFaviconResolver.ts`).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::client_access::is_supported_local_image_path;
use crate::http_native::resolve_contained_path;

const OWN: &[&str] = &[
    "favicon.svg",
    "favicon.ico",
    "favicon.png",
    "public/favicon.svg",
    "public/favicon.ico",
    "public/favicon.png",
    "app/favicon.ico",
    "app/favicon.png",
    "app/icon.svg",
    "app/icon.png",
    "app/icon.ico",
    "src/favicon.ico",
    "src/favicon.svg",
    "src/app/favicon.ico",
    "src/app/icon.svg",
    "src/app/icon.png",
    "assets/icon.svg",
    "assets/icon.png",
    "assets/logo.svg",
    "assets/logo.png",
];
const NESTED: &[&str] = &[
    "apps/web/public/favicon.svg",
    "apps/web/public/favicon.ico",
    "apps/web/public/favicon.png",
    "web/public/favicon.svg",
    "web/public/favicon.ico",
    "web/public/favicon.png",
];
/// Pages that may name the icon.
const SOURCES: &[&str] = &[
    "index.html",
    "public/index.html",
    "app/routes/__root.tsx",
    "src/routes/__root.tsx",
    "app/root.tsx",
    "src/root.tsx",
    "src/index.html",
];
const MAX_SOURCE_BYTES: u64 = 512 * 1024;
const MAX_APP_FOLDERS: usize = 16;

fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("favicon pattern")
}

static LINK_TAG: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)<link\b[^<>]*>"));
static TAG_REL: LazyLock<Regex> =
    LazyLock::new(|| pattern(r#"(?i)\brel=["'](?:icon|shortcut icon)["']"#));
static TAG_HREF: LazyLock<Regex> = LazyLock::new(|| pattern(r#"(?i)\bhref=["']([^"'?]+)"#));
static OBJECT_REL: LazyLock<Regex> =
    LazyLock::new(|| pattern(r#"(?i)\brel\s*:\s*["'](?:icon|shortcut icon)["']"#));
static OBJECT_HREF: LazyLock<Regex> =
    LazyLock::new(|| pattern(r#"(?i)\bhref\s*:\s*["']([^"'?]+)"#));

fn named_icon(source: &str) -> Option<&str> {
    let href = |found: regex::Captures<'_>| Some(found.get(1)?.start()..found.get(1)?.end());
    let in_tags = LINK_TAG
        .find_iter(source)
        .map(|tag| tag.as_str())
        .filter(|tag| TAG_REL.is_match(tag))
        .find_map(|tag| Some(&tag[href(TAG_HREF.captures(tag)?)?]));
    in_tags.or_else(|| {
        let mut objects = source.split('}').filter(|part| OBJECT_REL.is_match(part));
        objects.find_map(|part| Some(&part[href(OBJECT_HREF.captures(part)?)?]))
    })
}

/// The icon file, never one outside the project.
pub(crate) fn find(project: &Path) -> Option<PathBuf> {
    let existing = |relative: &str| {
        let path = resolve_contained_path(project, relative).ok()?;
        (is_supported_local_image_path(&path) && path.is_file()).then_some(path)
    };
    let declared = |source: &str| {
        let path = resolve_contained_path(project, source).ok()?;
        let file = std::fs::File::open(path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut head = Vec::new();
        file.take(MAX_SOURCE_BYTES).read_to_end(&mut head).ok()?;
        let head = String::from_utf8_lossy(&head);
        let href = named_icon(&head)?;
        let href = href.strip_prefix('/').unwrap_or(href);
        existing(&format!("public/{href}")).or_else(|| existing(href))
    };
    let in_app_folder = || {
        let is_app = |name: &String| {
            let name = name.to_ascii_lowercase();
            let words = ["web", "front", "dash", "app", "client", "site"];
            !name.starts_with('.') && words.iter().any(|word| name.contains(word))
        };
        let folders = std::fs::read_dir(project).ok()?.flatten();
        let names = folders.filter_map(|entry| entry.file_name().into_string().ok());
        let mut folders: Vec<String> = names.filter(is_app).collect();
        folders.sort();
        folders.truncate(MAX_APP_FOLDERS);
        folders.iter().find_map(|folder| {
            let mut kinds = ["svg", "ico", "png"].iter();
            kinds.find_map(|kind| existing(&format!("{folder}/public/favicon.{kind}")))
        })
    };
    OWN.iter()
        .find_map(|path| existing(path))
        .or_else(|| SOURCES.iter().find_map(|source| declared(source)))
        .or_else(|| NESTED.iter().find_map(|path| existing(path)))
        .or_else(in_app_folder)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_icon_a_page_names_is_found_inside_the_project_only() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let write = |path: &str, text: &str| {
            let path = project.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("readme.md", "");
        assert_eq!(find(&project), None);
        std::fs::write(dir.path().join("secret.png"), "x").unwrap();
        write("index.html", r#"<link rel="icon" href="../secret.png">"#);
        assert_eq!(find(&project), None);

        write("my-app/public/favicon.png", "x");
        let found = |path: &str| Some(std::fs::canonicalize(project.join(path)).unwrap());
        assert_eq!(find(&project), found("my-app/public/favicon.png"));
        write("public/brand.svg", "x");
        write("index.html", r#"<link href="/brand.svg?v=2" rel='icon'>"#);
        assert_eq!(find(&project), found("public/brand.svg"));
        write("index.html", "");
        write("src/root.tsx", r#"[{ rel: "icon", href: "/brand.svg" }]"#);
        assert_eq!(find(&project), found("public/brand.svg"));
        write("favicon.ico", "x");
        assert_eq!(find(&project), found("favicon.ico"));
    }
}
