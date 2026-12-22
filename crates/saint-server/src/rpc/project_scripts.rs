//! `projects.discoverScripts`: the package scripts of a project and the command that runs each
//! one with the project's own package manager (TypeScript `workspaceEntries.ts`).

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

const DEFAULT_DEPTH: u64 = 2;
const MAX_DEPTH: u64 = 3;
const MAX_TARGETS: usize = 80;
const MAX_PACKAGE_JSON_BYTES: u64 = 1024 * 1024;
const IGNORED_FOLDERS: [&str; 9] = [
    ".git",
    ".convex",
    "node_modules",
    ".next",
    ".turbo",
    "dist",
    "build",
    "out",
    ".cache",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Script {
    pub name: String,
    pub command: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScriptTarget {
    pub cwd: String,
    pub relative_path: String,
    pub package_json_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_name: Option<String>,
    pub scripts: Vec<Script>,
}

fn run_command(folder: &Path, script: &str) -> String {
    let has = |names: &[&str]| names.iter().any(|name| folder.join(name).exists());
    if has(&["bun.lock", "bun.lockb"]) {
        format!("bun run {script}")
    } else if has(&["pnpm-lock.yaml"]) {
        format!("pnpm run {script}")
    } else if has(&["yarn.lock"]) {
        format!("yarn {script}")
    } else {
        format!("npm run {script}")
    }
}

fn read_target(folder: &Path, relative_path: &str) -> Option<ScriptTarget> {
    let package_json = folder.join("package.json");
    let metadata = std::fs::metadata(&package_json).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_PACKAGE_JSON_BYTES {
        return None;
    }
    let package: Value =
        serde_json::from_str(&std::fs::read_to_string(&package_json).ok()?).ok()?;
    let mut scripts: Vec<Script> = package["scripts"]
        .as_object()?
        .iter()
        .filter(|(name, command)| {
            !name.trim().is_empty() && command.as_str().is_some_and(|c| !c.trim().is_empty())
        })
        .map(|(name, _)| Script {
            name: name.trim().to_string(),
            command: run_command(folder, name.trim()),
        })
        .collect();
    if scripts.is_empty() {
        return None;
    }
    scripts.sort_by_cached_key(|script| (script.name.to_lowercase(), script.name.clone()));
    Some(ScriptTarget {
        cwd: folder.to_string_lossy().into_owned(),
        relative_path: relative_path.to_string(),
        package_json_path: package_json.to_string_lossy().into_owned(),
        package_name: package["name"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string),
        scripts,
    })
}

/// Walks `root` level by level, so the nearest packages are kept when there are too many.
pub(crate) fn discover(root: &Path, depth: Option<u64>) -> Vec<ScriptTarget> {
    let max_depth = depth.unwrap_or(DEFAULT_DEPTH).min(MAX_DEPTH);
    let mut packages: Vec<(PathBuf, String)> = Vec::new();
    let mut level = vec![(root.to_path_buf(), String::new())];
    for depth in 0..=max_depth {
        let mut next = Vec::new();
        for (folder, relative) in level {
            if packages.len() >= MAX_TARGETS {
                break;
            }
            let Ok(entries) = std::fs::read_dir(&folder) else {
                continue;
            };
            let mut folders = Vec::new();
            let mut has_package = false;
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                match entry.file_type() {
                    Ok(kind) if kind.is_file() => has_package |= name == "package.json",
                    Ok(kind) if kind.is_dir() && !IGNORED_FOLDERS.contains(&name.as_str()) => {
                        folders.push(name);
                    }
                    _ => {}
                }
            }
            if depth < max_depth {
                folders.sort();
                next.extend(folders.into_iter().map(|name| {
                    let child = if relative.is_empty() {
                        name.clone()
                    } else {
                        format!("{relative}/{name}")
                    };
                    (folder.join(name), child)
                }));
            }
            if has_package {
                packages.push((folder, relative));
            }
        }
        level = next;
    }
    let mut targets: Vec<ScriptTarget> = packages
        .iter()
        .filter_map(|(folder, relative)| read_target(folder, relative))
        .collect();
    targets.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    targets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_each_script_with_the_folders_package_manager() {
        let scratch = crate::rpc::Scratch::create("scripts").unwrap();
        let root = scratch.0.as_path();
        let write = |file: &str, text: &str| {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            "package.json",
            r#"{"name":"root","scripts":{"start":"node .","dev":"vite","empty":" "}}"#,
        );
        write("bun.lock", "");
        write("apps/web/package.json", r#"{"scripts":{"dev":"next dev"}}"#);
        write("apps/web/yarn.lock", "");
        write("apps/api/package.json", r#"{"scripts":{"dev":"tsx ."}}"#);
        write(
            "node_modules/x/package.json",
            r#"{"scripts":{"dev":"bad"}}"#,
        );
        write("a/b/c/d/package.json", r#"{"scripts":{"dev":"too deep"}}"#);

        let found: Vec<(String, Vec<String>)> = discover(root, None)
            .into_iter()
            .map(|target| {
                let commands = target.scripts.into_iter().map(|s| s.command).collect();
                (target.relative_path, commands)
            })
            .collect();
        assert_eq!(
            found,
            [
                (
                    String::new(),
                    vec!["bun run dev".into(), "bun run start".into()]
                ),
                ("apps/api".into(), vec!["npm run dev".into()]),
                ("apps/web".into(), vec!["yarn dev".into()]),
            ]
        );
        assert_eq!(discover(root, Some(0)).len(), 1);
    }
}
