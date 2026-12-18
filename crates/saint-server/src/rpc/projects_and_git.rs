//! Native RPC handlers for `projects.*`, `filesystem.browse`, `shell.openInEditor`,
//! `git.*`, `gitLabAuth.*`, `githubInbox.*`, and `pullRequests.*`.

use std::{path::Path, sync::Arc};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::{AppState, http_native::resolve_contained_path, rpc_ws::RpcError};

fn file_version_sha256(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

fn req_str<'a>(payload: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::new(format!("Missing required field: {key}")))
}

fn is_ignored_dir(name: &str) -> bool {
    matches!(name, ".git" | "node_modules" | "target" | "dist" | ".next" | ".turbo" | ".cache")
}

pub async fn handle(state: Arc<AppState>, method: &str, payload: Value) -> Result<Value, RpcError> {
    match method {
        // --- Filesystem & Workspace ---
        "filesystem.browse" => {
            let partial = payload
                .get("partialPath")
                .or_else(|| payload.get("path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or(".");
            let base_cwd = payload
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let expanded = if partial == "~" {
                state.config.home_dir.to_string_lossy().into_owned()
            } else if let Some(rest) = partial.strip_prefix("~/").or_else(|| partial.strip_prefix("~\\")) {
                state.config.home_dir.join(rest).to_string_lossy().into_owned()
            } else if Path::new(partial).is_absolute() {
                partial.to_string()
            } else if let Some(cwd) = base_cwd {
                Path::new(cwd).join(partial).to_string_lossy().into_owned()
            } else {
                state.config.cwd.join(partial).to_string_lossy().into_owned()
            };
            let ends_with_sep = partial.ends_with('/') || partial.ends_with('\\');
            let target_path = Path::new(&expanded);
            let (parent_dir, prefix) = if ends_with_sep || target_path.is_dir() {
                (target_path.to_path_buf(), String::new())
            } else {
                (
                    target_path.parent().unwrap_or_else(|| Path::new("/")).to_path_buf(),
                    target_path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_lowercase())
                        .unwrap_or_default(),
                )
            };
            let mut entries = Vec::new();
            if let Ok(rd) = std::fs::read_dir(&parent_dir) {
                for entry in rd.flatten().take(500) {
                    let Ok(meta) = entry.metadata() else {
                        continue;
                    };
                    if !meta.is_dir() {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().to_string();
                    if !prefix.is_empty() && !name.to_lowercase().starts_with(&prefix) {
                        continue;
                    }
                    let full_path = entry.path();
                    let is_git_repo = full_path.join(".git").exists();
                    entries.push(json!({
                        "name": name,
                        "fullPath": full_path.to_string_lossy(),
                        "isGitRepository": is_git_repo,
                    }));
                }
            }
            entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
            let parent_str = parent_dir.to_string_lossy().into_owned();
            Ok(json!({
                "parentPath": if parent_str.is_empty() { "/".to_string() } else { parent_str },
                "entries": entries,
            }))
        }
        "projects.listDirectories" => {
            let cwd = req_str(&payload, "cwd")?;
            let rel_prefix = payload
                .get("relativePath")
                .and_then(Value::as_str)
                .map(|s| s.trim_matches('/').trim_matches('\\'))
                .filter(|s| !s.is_empty());
            let max_depth = payload
                .get("depth")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .clamp(1, 6) as usize;
            let include_files = payload
                .get("includeFiles")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let include_hidden = payload
                .get("includeHidden")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let root = Path::new(cwd);
            let target_dir = match rel_prefix {
                Some(rel) => root.join(rel),
                None => root.to_path_buf(),
            };
            let mut entries: Vec<Value> = Vec::new();
            for entry in WalkDir::new(&target_dir)
                .max_depth(max_depth)
                .into_iter()
                .filter_entry(|e| {
                    if e.depth() == 0 {
                        return true;
                    }
                    let name = e.file_name().to_string_lossy();
                    include_hidden || name != ".git"
                })
                .flatten()
            {
                if entry.depth() == 0 {
                    continue;
                }
                let is_dir = entry.file_type().is_dir();
                if !is_dir && !include_files {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                let rel = entry
                    .path()
                    .strip_prefix(root)
                    .unwrap_or(entry.path())
                    .to_string_lossy()
                    .replace('\\', "/");
                if rel.is_empty() {
                    continue;
                }
                let parent_path = Path::new(&rel)
                    .parent()
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .filter(|s| !s.is_empty());
                let mut obj = serde_json::Map::new();
                obj.insert("path".into(), json!(rel));
                obj.insert("name".into(), json!(name));
                obj.insert("kind".into(), json!(if is_dir { "directory" } else { "file" }));
                if let Some(pp) = parent_path {
                    obj.insert("parentPath".into(), json!(pp));
                }
                if is_dir {
                    let has_children = std::fs::read_dir(entry.path())
                        .ok()
                        .and_then(|mut rd| rd.next())
                        .is_some();
                    obj.insert("hasChildren".into(), json!(has_children));
                }
                entries.push(Value::Object(obj));
                if entries.len() >= 2000 {
                    break;
                }
            }
            entries.sort_by(|a, b| {
                let a_dir = a["kind"] == "directory";
                let b_dir = b["kind"] == "directory";
                b_dir
                    .cmp(&a_dir)
                    .then_with(|| a["path"].as_str().cmp(&b["path"].as_str()))
            });
            Ok(json!({ "entries": entries }))
        }
        "projects.searchEntries" => {
            let cwd = req_str(&payload, "cwd")?;
            let query = payload
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            let limit = payload
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(200)
                .clamp(1, 200) as usize;
            let kind_filter = payload.get("kind").and_then(Value::as_str);
            let root = Path::new(cwd);
            let mut entries = Vec::new();
            let mut truncated = false;
            for entry in WalkDir::new(root)
                .max_depth(8)
                .into_iter()
                .filter_entry(|e| {
                    e.depth() == 0
                        || !e.file_type().is_dir()
                        || !is_ignored_dir(&e.file_name().to_string_lossy())
                })
                .flatten()
            {
                if entry.depth() == 0 {
                    continue;
                }
                let kind = if entry.file_type().is_dir() {
                    "directory"
                } else {
                    "file"
                };
                if kind_filter.is_some_and(|k| k != kind) {
                    continue;
                }
                let rel = entry
                    .path()
                    .strip_prefix(root)
                    .unwrap_or(entry.path())
                    .to_string_lossy()
                    .replace('\\', "/");
                if rel.is_empty() {
                    continue;
                }
                if query.is_empty() || rel.to_lowercase().contains(&query) {
                    if entries.len() >= limit {
                        truncated = true;
                        break;
                    }
                    let mut obj = json!({
                        "path": rel,
                        "kind": kind,
                    });
                    if let Some(pp) = Path::new(&rel)
                        .parent()
                        .map(|p| p.to_string_lossy().replace('\\', "/"))
                        .filter(|s| !s.is_empty())
                    {
                        obj["parentPath"] = Value::String(pp);
                    }
                    entries.push(obj);
                }
            }
            Ok(json!({ "entries": entries, "truncated": truncated }))
        }
        "projects.searchLocalEntries" => {
            let root_path = payload
                .get("rootPath")
                .or_else(|| payload.get("cwd"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::with_code("Missing required field: rootPath", "INVALID_INPUT"))?;
            let query = payload
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            let limit = payload
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(50)
                .clamp(1, 100) as usize;
            let include_files = payload
                .get("includeFiles")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let root = Path::new(root_path);
            let mut entries = Vec::new();
            let mut truncated = false;
            for entry in WalkDir::new(root)
                .max_depth(8)
                .into_iter()
                .filter_entry(|e| {
                    e.depth() == 0
                        || !e.file_type().is_dir()
                        || !is_ignored_dir(&e.file_name().to_string_lossy())
                })
                .flatten()
            {
                if entry.depth() == 0 {
                    continue;
                }
                let is_dir = entry.file_type().is_dir();
                if !is_dir && !include_files {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                let rel = entry
                    .path()
                    .strip_prefix(root)
                    .unwrap_or(entry.path())
                    .to_string_lossy()
                    .replace('\\', "/");
                if rel.is_empty() || name.is_empty() {
                    continue;
                }
                if query.is_empty() || rel.to_lowercase().contains(&query) {
                    if entries.len() >= limit {
                        truncated = true;
                        break;
                    }
                    let mut obj = json!({
                        "path": rel,
                        "name": name,
                        "kind": if is_dir { "directory" } else { "file" },
                    });
                    if let Some(pp) = Path::new(&rel)
                        .parent()
                        .map(|p| p.to_string_lossy().replace('\\', "/"))
                        .filter(|s| !s.is_empty())
                    {
                        obj["parentPath"] = Value::String(pp);
                    }
                    entries.push(obj);
                }
            }
            Ok(json!({ "entries": entries, "truncated": truncated }))
        }
        "projects.searchContent" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let query = req_str(&payload, "query")?.to_lowercase();
            let limit = payload
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(100)
                .clamp(1, 100) as usize;
            let (matches, truncated) = tokio::task::spawn_blocking(move || {
                use std::io::{BufRead, BufReader};
                let root = Path::new(&cwd);
                let mut matches = Vec::new();
                for entry in WalkDir::new(root)
                    .max_depth(8)
                    .into_iter()
                    .filter_entry(|e| {
                        e.depth() == 0
                            || !e.file_type().is_dir()
                            || !is_ignored_dir(&e.file_name().to_string_lossy())
                    })
                    .flatten()
                {
                    if !entry.file_type().is_file() {
                        continue;
                    }
                    if entry.metadata().map(|m| m.len()).unwrap_or(0) > 1_048_576 {
                        continue;
                    }
                    let Ok(file) = std::fs::File::open(entry.path()) else {
                        continue;
                    };
                    let rel = entry
                        .path()
                        .strip_prefix(root)
                        .unwrap_or(entry.path())
                        .to_string_lossy()
                        .replace('\\', "/");
                    for (idx, line_res) in BufReader::new(file).lines().enumerate() {
                        let Ok(line) = line_res else {
                            break;
                        };
                        if line.to_lowercase().contains(&query) {
                            matches.push(json!({
                                "path": rel,
                                "lineNumber": idx + 1,
                                "lineText": line.chars().take(1024).collect::<String>(),
                            }));
                            if matches.len() >= limit {
                                return (matches, true);
                            }
                        }
                    }
                }
                (matches, false)
            })
            .await
            .unwrap_or_default();
            Ok(json!({ "matches": matches, "truncated": truncated }))
        }
        "projects.readFile" => {
            let cwd = req_str(&payload, "cwd")?;
            let rel = req_str(&payload, "relativePath")?;
            let max_bytes = payload
                .get("maxBytes")
                .and_then(Value::as_u64)
                .map(|n| n.clamp(1, 1_000_000) as usize);
            let target = resolve_contained_path(Path::new(cwd), rel).map_err(RpcError::new)?;
            let raw_bytes = std::fs::read(&target)
                .map_err(|e| RpcError::new(format!("Failed to read {rel}: {e}")))?;
            let truncated = max_bytes.is_some_and(|limit| raw_bytes.len() > limit);
            let slice = match max_bytes {
                Some(limit) if raw_bytes.len() > limit => &raw_bytes[..limit],
                _ => &raw_bytes[..],
            };
            let has_bom = slice.starts_with(&[0xEF, 0xBB, 0xBF]);
            let encoding = if has_bom { "utf8-bom" } else { "utf8" };
            let text_bytes = if has_bom { &slice[3..] } else { slice };
            let contents = String::from_utf8_lossy(text_bytes).into_owned();
            let has_crlf = contents.contains("\r\n");
            let stripped_crlf = if has_crlf {
                contents.replace("\r\n", "")
            } else {
                contents.clone()
            };
            let has_lf = stripped_crlf.contains('\n');
            let has_cr = stripped_crlf.contains('\r');
            let line_ending = match (has_crlf, has_lf, has_cr) {
                (true, false, false) => "crlf",
                (false, true, false) => "lf",
                (false, false, true) => "cr",
                (false, false, false) => "lf",
                _ => "mixed",
            };
            let meta = std::fs::symlink_metadata(&target).ok();
            let symlink = meta.as_ref().is_some_and(|m| m.file_type().is_symlink());
            let version = file_version_sha256(&raw_bytes);
            Ok(json!({
                "relativePath": rel,
                "contents": contents,
                "truncated": truncated,
                "version": version,
                "encoding": encoding,
                "lineEnding": line_ending,
                "symlink": symlink,
            }))
        }
        "projects.writeFile" => {
            let cwd = req_str(&payload, "cwd")?;
            let rel = req_str(&payload, "relativePath")?;
            let contents = payload.get("contents").and_then(Value::as_str).unwrap_or("");
            let expected_version = payload
                .get("expectedVersion")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let encoding = payload.get("encoding").and_then(Value::as_str);
            let line_ending = payload.get("lineEnding").and_then(Value::as_str);
            let target = resolve_contained_path(Path::new(cwd), rel).map_err(RpcError::new)?;
            if let Some(expected) = expected_version {
                if let Ok(existing) = std::fs::read(&target) {
                    let actual = file_version_sha256(&existing);
                    if actual != expected {
                        return Err(RpcError::new(
                            "File changed on disk. Reload before saving.",
                        ));
                    }
                }
            }
            let normalized = match line_ending {
                Some("crlf") => contents.replace("\r\n", "\n").replace('\r', "\n").replace('\n', "\r\n"),
                Some("cr") => contents.replace("\r\n", "\n").replace('\n', "\r"),
                Some("lf") => contents.replace("\r\n", "\n").replace('\r', "\n"),
                _ => contents.to_string(),
            };
            let mut bytes = Vec::with_capacity(normalized.len() + 3);
            if encoding == Some("utf8-bom") {
                bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
            }
            bytes.extend_from_slice(normalized.as_bytes());
            if let Some(parent) = target.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(&target, &bytes)
                .map_err(|e| RpcError::new(format!("Failed to write {rel}: {e}")))?;
            let version = file_version_sha256(&bytes);
            Ok(json!({ "relativePath": rel, "version": version }))
        }
        "projects.createEntry" => {
            let cwd = req_str(&payload, "cwd")?;
            let rel = req_str(&payload, "relativePath")?;
            let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("file");
            let target = resolve_contained_path(Path::new(cwd), rel).map_err(RpcError::new)?;
            if kind == "directory" {
                std::fs::create_dir_all(&target).map_err(|e| RpcError::new(e.to_string()))?;
            } else {
                if let Some(parent) = target.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                std::fs::write(&target, "").map_err(|e| RpcError::new(e.to_string()))?;
            }
            Ok(json!({ "relativePath": rel }))
        }
        "projects.renameEntry" => {
            let cwd = req_str(&payload, "cwd")?;
            let rel = req_str(&payload, "relativePath")?;
            let new_name = req_str(&payload, "newName")?;
            if new_name.contains('/') || new_name.contains('\\') || new_name == ".." {
                return Err(RpcError::new("Invalid newName."));
            }
            let root = Path::new(cwd);
            let src = resolve_contained_path(root, rel).map_err(RpcError::new)?;
            let kind = if std::fs::symlink_metadata(&src)
                .map(|m| m.is_dir())
                .unwrap_or(false)
            {
                "directory"
            } else {
                "file"
            };
            let dst = src.parent().unwrap_or(root).join(new_name);
            if dst.exists() {
                return Err(RpcError::with_code("Destination already exists.", "CONFLICT"));
            }
            std::fs::rename(&src, &dst).map_err(|e| RpcError::new(e.to_string()))?;
            let new_rel = dst
                .strip_prefix(std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()))
                .unwrap_or(&dst)
                .to_string_lossy()
                .replace('\\', "/");
            Ok(json!({ "relativePath": new_rel, "kind": kind }))
        }
        "projects.moveEntry" => {
            let cwd = req_str(&payload, "cwd")?;
            let src_rel = req_str(&payload, "relativePath")
                .or_else(|_| req_str(&payload, "sourcePath"))?;
            let root = Path::new(cwd);
            let src = resolve_contained_path(root, src_rel).map_err(RpcError::new)?;
            let kind = if std::fs::symlink_metadata(&src)
                .map(|m| m.is_dir())
                .unwrap_or(false)
            {
                "directory"
            } else {
                "file"
            };
            let dst_rel = if let Some(dest_dir) =
                payload.get("destinationDirectory").and_then(Value::as_str)
            {
                let file_name = src
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .ok_or_else(|| RpcError::new("Invalid source entry."))?;
                let trimmed = dest_dir.trim().trim_matches('/');
                if trimmed.is_empty() {
                    file_name
                } else {
                    format!("{trimmed}/{file_name}")
                }
            } else {
                req_str(&payload, "destinationPath")
                    .or_else(|_| req_str(&payload, "targetPath"))?
                    .to_string()
            };
            let dst = resolve_contained_path(root, &dst_rel).map_err(RpcError::new)?;
            if dst.exists() {
                return Err(RpcError::with_code("Destination already exists.", "CONFLICT"));
            }
            if let Some(parent) = dst.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::rename(&src, &dst).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "relativePath": dst_rel, "kind": kind }))
        }
        "projects.deleteEntry" => {
            let cwd = req_str(&payload, "cwd")?;
            let rel = req_str(&payload, "relativePath")?;
            let target = resolve_contained_path(Path::new(cwd), rel).map_err(RpcError::new)?;
            let meta = std::fs::symlink_metadata(&target)
                .map_err(|_| RpcError::with_code(format!("Entry not found: {rel}"), "NOT_FOUND"))?;
            let is_dir = meta.is_dir() && !meta.file_type().is_symlink();
            let kind = if is_dir { "directory" } else { "file" };
            if is_dir {
                std::fs::remove_dir_all(&target).map_err(|e| RpcError::new(e.to_string()))?;
            } else {
                std::fs::remove_file(&target).map_err(|e| RpcError::new(e.to_string()))?;
            }
            Ok(json!({ "relativePath": rel, "kind": kind }))
        }
        "projects.discoverScripts" => {
            let cwd = req_str(&payload, "cwd")?;
            let root = Path::new(cwd);
            let mut targets = Vec::new();
            let pkg_path = root.join("package.json");
            if let Ok(raw) = std::fs::read_to_string(&pkg_path) {
                if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                    let pkg_name = val
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    let scripts: Vec<Value> = val
                        .get("scripts")
                        .and_then(Value::as_object)
                        .map(|obj| {
                            obj.iter()
                                .filter_map(|(name, cmd)| {
                                    let name_trimmed = name.trim();
                                    let cmd_trimmed = cmd.as_str()?.trim();
                                    if name_trimmed.is_empty() || cmd_trimmed.is_empty() {
                                        return None;
                                    }
                                    Some(json!({
                                        "name": name_trimmed,
                                        "command": cmd_trimmed,
                                    }))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    if !scripts.is_empty() {
                        let mut target = json!({
                            "cwd": cwd,
                            "relativePath": "",
                            "packageJsonPath": pkg_path.to_string_lossy(),
                            "scripts": scripts,
                        });
                        if let Some(name) = pkg_name {
                            target["packageName"] = Value::String(name);
                        }
                        targets.push(target);
                    }
                }
            }
            Ok(json!({ "targets": targets }))
        }
        "projects.listDevServers" => {
            let cwd_filter = payload.get("cwd").and_then(Value::as_str);
            let servers = list_dev_servers_values(&state, cwd_filter).await;
            Ok(json!({ "servers": servers }))
        }
        "projects.runDevServer" => {
            let project_id = payload
                .get("projectId")
                .or_else(|| payload.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::with_code("Missing required field: projectId", "INVALID_INPUT"))?
                .to_string();
            let cwd = req_str(&payload, "cwd")?.to_string();
            let command = req_str(&payload, "command")?.to_string();
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("dev-server")
                .to_string();
            let mut cmd = if cfg!(windows) {
                let mut c = tokio::process::Command::new("cmd");
                c.args(["/C", &command]);
                c
            } else {
                let mut c = tokio::process::Command::new("sh");
                c.args(["-lc", &command]);
                c
            };
            cmd.current_dir(&cwd)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true);
            if let Some(env_map) = payload.get("env").and_then(Value::as_object) {
                for (k, v) in env_map {
                    if let Some(val) = v.as_str() {
                        cmd.env(k, val);
                    }
                }
            }
            #[cfg(windows)]
            cmd.creation_flags(0x0800_0000);
            let child = cmd
                .spawn()
                .map_err(|e| RpcError::new(format!("Failed to start dev server: {e}")))?;
            let pid = child.id();
            let started_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            if let Some(mut prev) = state.dev_servers.lock().await.insert(
                project_id.clone(),
                crate::DevServerProcess {
                    id: project_id.clone(),
                    name,
                    command: command.clone(),
                    cwd: cwd.clone(),
                    started_at: started_at.clone(),
                    child,
                },
            ) {
                let _ = prev.child.kill().await;
            }
            let server = json!({
                "projectId": project_id,
                "command": command,
                "cwd": cwd,
                "pid": pid,
                "startedAt": started_at,
                "status": "running",
            });
            let _ = state
                .events
                .dev_servers
                .send(json!({ "type": "upserted", "server": server }));
            Ok(json!({ "server": server }))
        }
        "projects.stopDevServer" => {
            let project_id = payload
                .get("projectId")
                .or_else(|| payload.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::with_code("Missing required field: projectId", "INVALID_INPUT"))?;
            let mut guard = state.dev_servers.lock().await;
            if let Some(mut entry) = guard.remove(project_id) {
                let _ = entry.child.kill().await;
                let _ = state.events.dev_servers.send(json!({
                    "type": "removed",
                    "projectId": project_id,
                    "reason": "stopped",
                }));
                Ok(json!({ "stopped": true }))
            } else {
                Ok(json!({ "stopped": false }))
            }
        }
        "projects.prewarmSearchIndex" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            tokio::task::spawn_blocking(move || {
                let _ = WalkDir::new(&cwd)
                    .max_depth(6)
                    .into_iter()
                    .filter_entry(|e| !is_ignored_dir(&e.file_name().to_string_lossy()))
                    .flatten()
                    .filter(|e| e.file_type().is_file())
                    .take(2000)
                    .count();
            });
            Ok(json!({ "started": true }))
        }
        "projects.resolveWorkspaceFileReferences" => {
            let cwd = req_str(&payload, "cwd")?;
            let root = Path::new(cwd);
            let refs: Vec<String> = payload
                .get("relativePaths")
                .or_else(|| payload.get("references"))
                .or_else(|| payload.get("paths"))
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(ToString::to_string).collect())
                .unwrap_or_default();
            let mut resolved = Vec::with_capacity(refs.len());
            for r in refs {
                let matched = resolve_contained_path(root, &r)
                    .ok()
                    .filter(|p| p.exists())
                    .map(|p| {
                        let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
                        p.strip_prefix(&canon_root)
                            .unwrap_or(&p)
                            .to_string_lossy()
                            .replace('\\', "/")
                    });
                resolved.push(matched.map(Value::String).unwrap_or(Value::Null));
            }
            Ok(json!({ "relativePaths": resolved }))
        }
        "projects.resolveOutOfRootFileReference" => {
            let cwd = req_str(&payload, "cwd")?;
            let rel = req_str(&payload, "relativePath")?;
            let home_canon = std::fs::canonicalize(&state.config.home_dir)
                .unwrap_or_else(|_| state.config.home_dir.clone());
            let mut full_path: Option<String> = None;
            let mut cursor = std::fs::canonicalize(cwd)
                .unwrap_or_else(|_| Path::new(cwd).to_path_buf());
            while let Some(parent) = cursor.parent() {
                if !parent.starts_with(&home_canon) && parent != home_canon {
                    break;
                }
                let candidate = parent.join(rel);
                if candidate.is_file() {
                    if let Ok(canon) = std::fs::canonicalize(&candidate) {
                        if canon.starts_with(&home_canon) {
                            full_path = Some(canon.to_string_lossy().into_owned());
                            break;
                        }
                    }
                }
                if parent == home_canon {
                    break;
                }
                cursor = parent.to_path_buf();
            }
            Ok(json!({ "fullPath": full_path }))
        }
        "projects.createLocalFilePreviewGrant" => {
            let _path = req_str(&payload, "path")?;
            let expires_at = (chrono::Utc::now() + chrono::Duration::minutes(10))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            Ok(json!({
                "grant": uuid::Uuid::new_v4().to_string(),
                "expiresAt": expires_at,
            }))
        }
        "projects.createHtmlPreviewGrant" => {
            let path = req_str(&payload, "path")?;
            let entry_name = Path::new(path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "index.html".to_string());
            Ok(json!({
                "grant": uuid::Uuid::new_v4().to_string(),
                "entryName": entry_name,
            }))
        }
        "shell.openInEditor" => {
            let target = payload
                .get("path")
                .or_else(|| payload.get("cwd"))
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing path or cwd."))?;
            let editor = payload.get("editor").and_then(Value::as_str).unwrap_or("cursor");
            let bin = if cfg!(target_os = "windows") {
                match editor {
                    "vscode" | "code" => "code.cmd",
                    "cursor" => "cursor.cmd",
                    "windsurf" => "windsurf.cmd",
                    "zed" => "zed.exe",
                    _ => "cmd",
                }
            } else {
                match editor {
                    "vscode" | "code" => "code",
                    "cursor" => "cursor",
                    "zed" => "zed",
                    "windsurf" => "windsurf",
                    _ if cfg!(target_os = "macos") => "open",
                    _ => "xdg-open",
                }
            };
            let mut cmd = tokio::process::Command::new(bin);
            if bin == "cmd" {
                cmd.args(["/C", "start", "", target]);
            } else {
                cmd.arg(target);
            }
            #[cfg(windows)]
            cmd.creation_flags(0x0800_0000);
            let _ = cmd.spawn();
            Ok(Value::Null)
        }

        // --- Git ---
        "git.status" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let result = tokio::task::spawn_blocking(move || {
                let cwd_path = Path::new(&cwd);
                let Ok(st) = saint_git::git_status(cwd_path) else {
                    return json!({
                        "isRepo": false,
                        "hasOriginRemote": false,
                        "isDefaultBranch": false,
                        "branch": Value::Null,
                        "hasWorkingTreeChanges": false,
                        "workingTree": { "files": [], "insertions": 0, "deletions": 0 },
                        "hasUpstream": false,
                        "upstreamBranch": Value::Null,
                        "aheadCount": 0,
                        "behindCount": 0,
                        "pr": Value::Null,
                    });
                };
                let stats = if st.entries.is_empty() {
                    saint_git::GitDiffStats {
                        files_changed: 0,
                        insertions: 0,
                        deletions: 0,
                    }
                } else {
                    saint_git::git_working_tree_diff_stats(cwd_path).unwrap_or(
                        saint_git::GitDiffStats {
                            files_changed: 0,
                            insertions: 0,
                            deletions: 0,
                        },
                    )
                };
                let files: Vec<Value> = st
                    .entries
                    .iter()
                    .map(|e| json!({ "path": e.path, "status": e.status, "insertions": 0, "deletions": 0 }))
                    .collect();
                let has_changes = !files.is_empty();
                json!({
                    "isRepo": true,
                    "hasOriginRemote": false,
                    "isDefaultBranch": matches!(st.branch.as_deref(), Some("main" | "master")),
                    "branch": st.branch,
                    "hasWorkingTreeChanges": has_changes,
                    "workingTree": {
                        "files": files,
                        "insertions": stats.insertions,
                        "deletions": stats.deletions,
                    },
                    "hasUpstream": st.upstream.is_some(),
                    "upstreamBranch": st.upstream,
                    "aheadCount": st.ahead,
                    "behindCount": st.behind,
                    "pr": Value::Null,
                })
            })
            .await
            .map_err(|e| RpcError::new(e.to_string()))?;
            Ok(result)
        }
        "git.listBranches" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            if !saint_git::git_is_repo(cwd) {
                return Ok(json!({
                    "branches": [],
                    "isRepo": false,
                    "hasOriginRemote": false,
                }));
            }
            let raw_branches = saint_git::git_list_branches(cwd).unwrap_or_default();
            let branches: Vec<Value> = raw_branches
                .iter()
                .map(|b| {
                    let is_default = matches!(b.name.as_str(), "main" | "master")
                        || (raw_branches.len() == 1 && b.current);
                    json!({
                        "name": b.name,
                        "current": b.current,
                        "isDefault": is_default,
                        "worktreePath": Value::Null,
                    })
                })
                .collect();
            let has_origin = saint_git::git_status(cwd)
                .map(|s| s.upstream.is_some())
                .unwrap_or(false);
            Ok(json!({
                "branches": branches,
                "isRepo": true,
                "hasOriginRemote": has_origin,
            }))
        }
        "git.init" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            saint_git::git_init(cwd).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(Value::Null)
        }
        "git.createBranch" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let branch = req_str(&payload, "branch")?;
            let start = payload.get("startPoint").and_then(Value::as_str);
            saint_git::git_create_branch(cwd, branch, start).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(Value::Null)
        }
        "git.checkout" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let branch = req_str(&payload, "branch")?;
            saint_git::git_checkout(cwd, branch).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(Value::Null)
        }
        "git.pull" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let status_before = saint_git::git_status(cwd).ok();
            let out = saint_git::git_pull(cwd).map_err(|e| RpcError::new(e.to_string()))?;
            let branch = status_before
                .as_ref()
                .and_then(|s| s.branch.clone())
                .unwrap_or_else(|| "HEAD".to_string());
            let upstream = status_before.and_then(|s| s.upstream);
            let pull_status = if out.to_lowercase().contains("already up to date") {
                "skipped_up_to_date"
            } else {
                "pulled"
            };
            Ok(json!({
                "status": pull_status,
                "branch": branch,
                "upstreamBranch": upstream,
            }))
        }
        "git.stageFiles" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let paths: Vec<String> = payload
                .get("paths")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(ToString::to_string).collect())
                .unwrap_or_default();
            saint_git::git_stage_files(cwd, &paths).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "ok": true }))
        }
        "git.unstageFiles" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let paths: Vec<String> = payload
                .get("paths")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(ToString::to_string).collect())
                .unwrap_or_default();
            saint_git::git_unstage_files(cwd, &paths).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "ok": true }))
        }
        "git.readWorkingTreeDiff" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let scope = payload
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or("workingTree")
                .to_string();
            let compare_ref = payload
                .get("compareRef")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let file_path = payload
                .get("filePath")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let diff = tokio::task::spawn_blocking(move || {
                saint_git::git_read_working_tree_diff_scoped(
                    Path::new(&cwd),
                    &scope,
                    compare_ref.as_deref(),
                    file_path.as_deref(),
                )
            })
            .await
            .map_err(|e| RpcError::new(e.to_string()))?
            .map_err(|e| RpcError::new(e.to_string()))?;
            const MAX_DIFF_BYTES: usize = 2_000_000;
            let (patch, truncated) = if diff.len() > MAX_DIFF_BYTES {
                let mut end = MAX_DIFF_BYTES;
                while end > 0 && !diff.is_char_boundary(end) {
                    end -= 1;
                }
                (diff[..end].to_string(), true)
            } else {
                (diff, false)
            };
            Ok(json!({ "patch": patch, "truncated": truncated }))
        }
        "git.workingTreeDiffStats" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let scope = payload
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or("workingTree")
                .to_string();
            let compare_ref = payload
                .get("compareRef")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let stats = tokio::task::spawn_blocking(move || {
                saint_git::git_working_tree_diff_stats_scoped(
                    Path::new(&cwd),
                    &scope,
                    compare_ref.as_deref(),
                )
            })
            .await
            .map_err(|e| RpcError::new(e.to_string()))?
            .map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({
                "additions": stats.insertions,
                "deletions": stats.deletions,
                "fileCount": stats.files_changed,
            }))
        }
        "git.readFileAtRev" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let file_path = payload
                .get("filePath")
                .or_else(|| payload.get("relativePath"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::new("Missing required field: filePath"))?
                .to_string();
            let rev = payload.get("rev").and_then(Value::as_str).map(ToString::to_string);
            let base = payload.get("base").and_then(Value::as_str).map(ToString::to_string);
            let max_bytes = payload
                .get("maxBytes")
                .and_then(Value::as_u64)
                .map(|n| n.clamp(1, 1_000_000) as usize)
                .unwrap_or(1_000_000);
            let res = tokio::task::spawn_blocking(move || {
                saint_git::git_read_file_at_rev_detailed(
                    Path::new(&cwd),
                    rev.as_deref(),
                    base.as_deref(),
                    &file_path,
                )
            })
            .await
            .map_err(|e| RpcError::new(e.to_string()))?;
            let (contents, truncated) = if res.contents.len() > max_bytes {
                let mut end = max_bytes;
                while end > 0 && !res.contents.is_char_boundary(end) {
                    end -= 1;
                }
                (res.contents[..end].to_string(), true)
            } else {
                (res.contents, false)
            };
            Ok(json!({
                "contents": contents,
                "resolvedRev": res.resolved_rev,
                "missing": res.missing,
                "truncated": truncated,
            }))
        }
        "git.listRecentCommits" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
            let raw_commits =
                saint_git::git_list_recent_commits(cwd, limit).map_err(|e| RpcError::new(e.to_string()))?;
            let commits: Vec<Value> = raw_commits
                .into_iter()
                .map(|c| {
                    json!({
                        "sha": c.hash,
                        "shortSha": c.short_hash,
                        "subject": c.subject,
                        "committedAt": c.authored_at,
                    })
                })
                .collect();
            Ok(json!({ "commits": commits }))
        }
        "git.blameLine" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let rel = payload
                .get("filePath")
                .or_else(|| payload.get("relativePath"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::with_code("Missing required field: filePath", "INVALID_INPUT"))?;
            let line = payload.get("line").and_then(Value::as_u64).unwrap_or(1) as u32;
            let raw = saint_git::git_blame_line(cwd, rel, line).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(parse_git_blame_porcelain(&raw))
        }
        "git.stashInfo" => {
            let cwd = req_str(&payload, "cwd")?;
            let list_out = tokio::process::Command::new("git")
                .args(["-C", cwd, "stash", "list", "-n", "1", "--format=%gd%x09%gs"])
                .output()
                .await
                .map_err(|e| RpcError::new(format!("Failed to execute git: {e}")))?;
            if !list_out.status.success() {
                return Err(RpcError::new("Failed to read stash."));
            }
            let stash_line = String::from_utf8_lossy(&list_out.stdout).trim().to_string();
            let (stash_ref, message) = match stash_line.split_once('\t') {
                Some((r, m)) => (r.trim().to_string(), m.trim().to_string()),
                None => (stash_line.clone(), stash_line),
            };
            if stash_ref.is_empty() || message.is_empty() {
                return Err(RpcError::with_code("No stash entry is available.", "NOT_FOUND"));
            }
            let branch = tokio::process::Command::new("git")
                .args(["-C", cwd, "branch", "--show-current"])
                .output()
                .await
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty());
            let files: Vec<String> = tokio::process::Command::new("git")
                .args(["-C", cwd, "stash", "show", "--include-untracked", "--name-only", &stash_ref])
                .output()
                .await
                .ok()
                .filter(|o| o.status.success())
                .map(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .lines()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!({
                "cwd": cwd,
                "branch": branch,
                "stashRef": stash_ref,
                "message": message,
                "files": files,
            }))
        }
        "git.stashDrop" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let stash_ref = payload.get("stashRef").and_then(Value::as_str);
            saint_git::git_stash_drop(cwd, stash_ref).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(Value::Null)
        }
        "git.stashAndCheckout" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let branch = req_str(&payload, "branch")?;
            let _ = saint_git::git_stash_push(cwd, Some("saint-auto-stash"));
            saint_git::git_checkout(cwd, branch).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(Value::Null)
        }
        "git.createWorktree" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let branch = req_str(&payload, "branch")?;
            let wt_path = payload
                .get("path")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("/tmp/saint-wt-{}", uuid::Uuid::new_v4()));
            let new_branch = payload.get("newBranch").and_then(Value::as_bool).unwrap_or(true);
            saint_git::git_create_worktree(cwd, &wt_path, branch, new_branch, None)
                .map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "worktree": { "path": wt_path, "branch": branch } }))
        }
        "git.removeWorktree" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let wt_path = req_str(&payload, "path")?;
            let force = payload.get("force").and_then(Value::as_bool).unwrap_or(false);
            saint_git::git_remove_worktree(cwd, wt_path, force).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(Value::Null)
        }
        "git.removeIndexLock" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let _ = saint_git::git_remove_index_lock(cwd).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(Value::Null)
        }
        "git.runStackedAction" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let action = payload.get("action").and_then(Value::as_str).unwrap_or("commit");
            let msg = payload.get("commitMessage").and_then(Value::as_str).unwrap_or("chore: update");
            if action.contains("commit") {
                saint_git::git_stage_files(cwd, &[]).map_err(|e| RpcError::new(e.to_string()))?;
                saint_git::git_commit(cwd, msg).map_err(|e| RpcError::new(e.to_string()))?;
            }
            if action.contains("push") {
                saint_git::git_push(cwd, None, None).map_err(|e| RpcError::new(e.to_string()))?;
            }
            Ok(json!({ "ok": true, "action": action }))
        }
        "git.githubRepository" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let out = tokio::process::Command::new("git")
                .args(["-C", &cwd, "remote", "get-url", "origin"])
                .output()
                .await
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default();
            let parsed = parse_github_remote(&out);
            let repositories: Vec<Value> = parsed.iter().cloned().collect();
            Ok(json!({
                "repository": parsed.unwrap_or(Value::Null),
                "repositories": repositories,
            }))
        }
        "git.resolvePullRequest" | "git.pullRequestSnapshot" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let pr_ref = payload
                .get("reference")
                .or_else(|| payload.get("branch"))
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let mut args = vec![
                "pr".to_string(),
                "view".to_string(),
                "--json".to_string(),
                "number,title,url,baseRefName,headRefName,state,isDraft,mergeable,additions,deletions,changedFiles,statusCheckRollup".to_string(),
            ];
            if let Some(r) = pr_ref.filter(|s| !s.is_empty()) {
                args.insert(2, r);
            }
            let out = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                tokio::process::Command::new("gh")
                    .args(&args)
                    .current_dir(&cwd)
                    .output(),
            )
            .await
            .map_err(|_| RpcError::new("Timed out querying GitHub pull request."))?
            .map_err(|e| RpcError::new(format!("Failed to execute gh CLI: {e}")))?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                return Err(RpcError::new(if stderr.is_empty() {
                    "No pull request found for current branch.".to_string()
                } else {
                    stderr
                }));
            }
            let raw: Value = serde_json::from_slice(&out.stdout)
                .map_err(|e| RpcError::new(format!("Invalid gh pr view JSON: {e}")))?;
            let state_str = match raw["state"].as_str().unwrap_or("OPEN") {
                "MERGED" => "merged",
                "CLOSED" => "closed",
                _ => "open",
            };
            let mergeability = match raw["mergeable"].as_str().unwrap_or("UNKNOWN") {
                "MERGEABLE" => "mergeable",
                "CONFLICTING" => "conflicting",
                _ => "unknown",
            };
            let pr_obj = json!({
                "number": raw["number"].as_u64().unwrap_or(1),
                "title": raw["title"].as_str().unwrap_or("Pull Request"),
                "url": raw["url"].as_str().unwrap_or(""),
                "baseBranch": raw["baseRefName"].as_str().unwrap_or("main"),
                "headBranch": raw["headRefName"].as_str().unwrap_or("HEAD"),
                "state": state_str,
                "isDraft": raw["isDraft"].as_bool().unwrap_or(false),
                "mergeability": mergeability,
                "additions": raw["additions"].as_u64(),
                "deletions": raw["deletions"].as_u64(),
                "changedFiles": raw["changedFiles"].as_u64(),
            });
            if method == "git.resolvePullRequest" {
                Ok(json!({ "pullRequest": pr_obj }))
            } else {
                let checks: Vec<Value> = raw["statusCheckRollup"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .map(|c| {
                                let conclusion = c["conclusion"]
                                    .as_str()
                                    .or_else(|| c["state"].as_str())
                                    .unwrap_or("PENDING");
                                let mapped = match conclusion {
                                    "SUCCESS" => "success",
                                    "FAILURE" | "ERROR" | "TIMED_OUT" => "failure",
                                    "SKIPPED" => "skipped",
                                    "NEUTRAL" => "neutral",
                                    "CANCELLED" => "cancelled",
                                    _ => "pending",
                                };
                                json!({
                                    "name": c["name"].as_str().or_else(|| c["context"].as_str()).unwrap_or("check"),
                                    "status": mapped,
                                    "url": c["detailsUrl"].as_str().or_else(|| c["targetUrl"].as_str()),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(json!({
                    "pullRequest": pr_obj,
                    "checks": checks,
                    "comments": [],
                    "commentsTruncated": false,
                    "commentsError": Value::Null,
                }))
            }
        }
        "git.summarizeDiff" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let scope = payload
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or("workingTree")
                .to_string();
            let summary = tokio::task::spawn_blocking(move || {
                let path = Path::new(&cwd);
                let stats = saint_git::git_working_tree_diff_stats_scoped(path, &scope, None)
                    .unwrap_or(saint_git::GitDiffStats {
                        files_changed: 0,
                        insertions: 0,
                        deletions: 0,
                    });
                let status = saint_git::git_status(path).ok();
                let files: Vec<String> = status
                    .map(|s| s.entries.into_iter().take(12).map(|e| e.path).collect())
                    .unwrap_or_default();
                if stats.files_changed == 0 && files.is_empty() {
                    "Working tree is clean (no uncommitted changes).".to_string()
                } else {
                    format!(
                        "{} file(s) changed (+{} / -{}): {}",
                        stats.files_changed.max(files.len() as u32),
                        stats.insertions,
                        stats.deletions,
                        files.join(", ")
                    )
                }
            })
            .await
            .map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "summary": summary }))
        }

        // --- GitLab Auth / GitHub Inbox / Pull Requests ---
        "gitLabAuth.status" => Ok(state.gitlab_auth.status().await),
        "gitLabAuth.startLogin" => {
            let gitlab_url = payload
                .get("gitlabUrl")
                .or_else(|| payload.get("hostname"))
                .and_then(Value::as_str);
            Ok(state
                .gitlab_auth
                .start_login(gitlab_url, &state.events.gitlab_auth)
                .await)
        }
        "gitLabAuth.cancelLogin" => {
            Ok(state.gitlab_auth.cancel_login(&state.events.gitlab_auth).await)
        }
        "gitLabAuth.logout" => Ok(state.gitlab_auth.logout(&state.events.gitlab_auth).await),
        "githubInbox.list" => {
            let viewer_login = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                tokio::process::Command::new("gh")
                    .args(["api", "user", "--jq", ".login"])
                    .output(),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
            .filter(|login| !login.is_empty());

            let items: Vec<Value> = if viewer_login.is_some() {
                tokio::time::timeout(
                    std::time::Duration::from_secs(8),
                    tokio::process::Command::new("gh")
                        .args([
                            "search",
                            "prs",
                            "--review-requested=@me",
                            "--state=open",
                            "--limit=30",
                            "--json",
                            "number,title,url,repository,author,updatedAt,isDraft",
                        ])
                        .output(),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .filter(|o| o.status.success())
                .and_then(|o| serde_json::from_slice::<Vec<Value>>(&o.stdout).ok())
                .unwrap_or_default()
            } else {
                Vec::new()
            };
            let count = items.len();
            Ok(json!({
                "viewer": viewer_login.map(Value::String).unwrap_or(Value::Null),
                "items": items,
                "errors": [],
                "repositoryBatches": [],
                "rateLimit": Value::Null,
                "reviewRequestedCount": count,
                "reviewRequestedCountIncomplete": false,
            }))
        }
        "pullRequests.getAutoFix" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("");
            let Some(db_mutex) = &state.db else {
                return Err(RpcError::new("Auto-fix state needs the Saint database."));
            };
            let db = db_mutex.lock().map_err(|_| RpcError::new("Saint database is unavailable."))?;
            let states = db
                .list_pull_request_auto_fix_json(thread_id)
                .map_err(|error| RpcError::new(format!("Failed to read auto-fix state: {error}")))?;
            Ok(json!({ "states": states }))
        }
        "pullRequests.setAutoFix" => crate::pr_auto_fix::set_auto_fix(&state, payload).await,
        other => Err(RpcError::with_code(
            format!("Unsupported project/git RPC: {other}"),
            "METHOD_NOT_FOUND",
        )),
    }
}

fn parse_git_blame_porcelain(raw: &str) -> Value {
    let mut sha = String::new();
    let mut author = String::new();
    let mut author_email = String::new();
    let mut author_time = String::new();
    let mut summary = String::new();
    for (idx, line) in raw.lines().enumerate() {
        if idx == 0 {
            if let Some(first) = line.split_whitespace().next() {
                sha = first.to_string();
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("author ") {
            author = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("author-mail ") {
            author_email = rest.trim().trim_matches(['<', '>']).to_string();
        } else if let Some(rest) = line.strip_prefix("author-time ") {
            if let Ok(secs) = rest.trim().parse::<i64>() {
                if let Some(dt) = chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0) {
                    author_time = dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
                }
            }
        } else if let Some(rest) = line.strip_prefix("summary ") {
            summary = rest.trim().to_string();
        }
    }
    let uncommitted = sha.is_empty() || sha.bytes().all(|b| b == b'0');
    let short_sha = if sha.len() >= 7 {
        sha[..7].to_string()
    } else {
        sha.clone()
    };
    json!({
        "sha": sha,
        "shortSha": short_sha,
        "author": author,
        "authorEmail": author_email,
        "authorTime": author_time,
        "summary": summary,
        "uncommitted": uncommitted,
    })
}

fn parse_github_remote(remote: &str) -> Option<Value> {
    let trimmed = remote.trim().trim_end_matches(".git");
    let slug = if let Some(rest) = trimmed.strip_prefix("git@github.com:") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("https://github.com/") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("http://github.com/") {
        rest
    } else {
        trimmed.strip_prefix("ssh://git@github.com/")?
    };
    let slug = slug.trim_matches('/');
    if slug.split('/').count() < 2 {
        return None;
    }
    Some(json!({
        "nameWithOwner": slug,
        "url": format!("https://github.com/{slug}"),
    }))
}

pub async fn list_dev_servers_values(state: &AppState, cwd_filter: Option<&str>) -> Vec<Value> {
    let mut guard = state.dev_servers.lock().await;
    let mut dead = Vec::new();
    let mut servers = Vec::new();
    for (id, proc_entry) in guard.iter_mut() {
        if let Ok(Some(_)) = proc_entry.child.try_wait() {
            dead.push(id.clone());
            continue;
        }
        if cwd_filter.is_none() || cwd_filter == Some(proc_entry.cwd.as_str()) {
            servers.push(json!({
                "projectId": proc_entry.id,
                "command": proc_entry.command,
                "cwd": proc_entry.cwd,
                "pid": proc_entry.child.id(),
                "startedAt": proc_entry.started_at,
                "status": "running",
            }));
        }
    }
    for id in dead {
        guard.remove(&id);
    }
    servers
}
