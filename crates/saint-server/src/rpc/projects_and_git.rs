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
            let dir_str = payload
                .get("path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(".");
            let dir = Path::new(dir_str);
            let mut entries = Vec::new();
            if let Ok(rd) = std::fs::read_dir(dir) {
                for entry in rd.flatten().take(500) {
                    let meta = entry.metadata().ok();
                    let name = entry.file_name().to_string_lossy().to_string();
                    entries.push(json!({
                        "name": name,
                        "path": entry.path().to_string_lossy(),
                        "isDirectory": meta.as_ref().map(|m| m.is_dir()).unwrap_or(false),
                        "size": meta.as_ref().map(|m| m.len()).unwrap_or(0),
                    }));
                }
            }
            entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
            Ok(json!({
                "path": dir_str,
                "parentPath": dir.parent().map(|p| p.to_string_lossy().to_string()),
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
        "projects.searchEntries" | "projects.searchLocalEntries" => {
            let cwd = req_str(&payload, "cwd")?;
            let query = payload.get("query").and_then(Value::as_str).unwrap_or("").to_lowercase();
            let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(200).min(2000) as usize;
            let root = Path::new(cwd);
            let mut entries = Vec::new();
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
                let rel = entry
                    .path()
                    .strip_prefix(root)
                    .unwrap_or(entry.path())
                    .to_string_lossy()
                    .replace('\\', "/");
                if query.is_empty() || rel.to_lowercase().contains(&query) {
                    entries.push(json!({
                        "path": rel,
                        "kind": if entry.file_type().is_dir() { "directory" } else { "file" },
                        "score": 1.0,
                    }));
                    if entries.len() >= limit {
                        break;
                    }
                }
            }
            Ok(json!({ "entries": entries, "truncated": entries.len() >= limit }))
        }
        "projects.searchContent" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let query = req_str(&payload, "query")?.to_lowercase();
            let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(100).min(1000) as usize;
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
                                "line": idx + 1,
                                "text": line.chars().take(300).collect::<String>(),
                            }));
                            if matches.len() >= limit {
                                return (matches, true);
                            }
                        }
                    }
                }
                let truncated = matches.len() >= limit;
                (matches, truncated)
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
            let dst = src.parent().unwrap_or(root).join(new_name);
            std::fs::rename(&src, &dst).map_err(|e| RpcError::new(e.to_string()))?;
            let new_rel = dst
                .strip_prefix(std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()))
                .unwrap_or(&dst)
                .to_string_lossy()
                .replace('\\', "/");
            Ok(json!({ "relativePath": new_rel }))
        }
        "projects.moveEntry" => {
            let cwd = req_str(&payload, "cwd")?;
            let src_rel = req_str(&payload, "sourcePath")
                .or_else(|_| req_str(&payload, "relativePath"))?;
            let dst_rel = req_str(&payload, "destinationPath")
                .or_else(|_| req_str(&payload, "targetPath"))?;
            let root = Path::new(cwd);
            let src = resolve_contained_path(root, src_rel).map_err(RpcError::new)?;
            let dst = resolve_contained_path(root, dst_rel).map_err(RpcError::new)?;
            std::fs::rename(&src, &dst).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "relativePath": dst_rel }))
        }
        "projects.deleteEntry" => {
            let cwd = req_str(&payload, "cwd")?;
            let rel = req_str(&payload, "relativePath")?;
            let target = resolve_contained_path(Path::new(cwd), rel).map_err(RpcError::new)?;
            if target.is_dir() {
                std::fs::remove_dir_all(&target).map_err(|e| RpcError::new(e.to_string()))?;
            } else if target.exists() {
                std::fs::remove_file(&target).map_err(|e| RpcError::new(e.to_string()))?;
            }
            Ok(json!({ "deleted": true }))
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
                        "id": proc_entry.id,
                        "name": proc_entry.name,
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
            Ok(json!({ "servers": servers }))
        }
        "projects.runDevServer" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let command = req_str(&payload, "command")?.to_string();
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("dev-server")
                .to_string();
            let id = payload
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("dev-{}", uuid::Uuid::new_v4()));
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
            #[cfg(windows)]
            cmd.creation_flags(0x0800_0000);
            let child = cmd
                .spawn()
                .map_err(|e| RpcError::new(format!("Failed to start dev server: {e}")))?;
            let pid = child.id();
            let started_at = chrono::Utc::now().to_rfc3339();
            state.dev_servers.lock().await.insert(
                id.clone(),
                crate::DevServerProcess {
                    id: id.clone(),
                    name: name.clone(),
                    command: command.clone(),
                    cwd: cwd.clone(),
                    started_at: started_at.clone(),
                    child,
                },
            );
            Ok(json!({
                "id": id,
                "name": name,
                "command": command,
                "cwd": cwd,
                "pid": pid,
                "startedAt": started_at,
                "status": "running",
            }))
        }
        "projects.stopDevServer" => {
            let id = req_str(&payload, "id")?;
            let mut guard = state.dev_servers.lock().await;
            if let Some(mut entry) = guard.remove(id) {
                let _ = entry.child.kill().await;
                Ok(json!({ "stopped": true, "id": id }))
            } else {
                Err(RpcError::new(format!("Dev server not found: {id}")))
            }
        }
        "projects.prewarmSearchIndex" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let count = tokio::task::spawn_blocking(move || {
                WalkDir::new(&cwd)
                    .max_depth(6)
                    .into_iter()
                    .filter_entry(|e| !is_ignored_dir(&e.file_name().to_string_lossy()))
                    .flatten()
                    .filter(|e| e.file_type().is_file())
                    .take(2000)
                    .count()
            })
            .await
            .unwrap_or(0);
            Ok(json!({ "indexedFiles": count }))
        }
        "projects.resolveWorkspaceFileReferences" | "projects.resolveOutOfRootFileReference" => {
            let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or(".");
            let root = Path::new(cwd);
            let refs: Vec<String> = payload
                .get("references")
                .or_else(|| payload.get("paths"))
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(ToString::to_string).collect())
                .or_else(|| {
                    payload
                        .get("path")
                        .and_then(Value::as_str)
                        .map(|s| vec![s.to_string()])
                })
                .unwrap_or_default();
            let mut resolved = Vec::new();
            for r in refs {
                let candidate = if method == "projects.resolveOutOfRootFileReference" {
                    Path::new(&r).to_path_buf()
                } else {
                    match resolve_contained_path(root, &r) {
                        Ok(p) => p,
                        Err(_) => continue,
                    }
                };
                if let Ok(meta) = std::fs::metadata(&candidate) {
                    resolved.push(json!({
                        "path": r,
                        "absolutePath": candidate.to_string_lossy(),
                        "exists": true,
                        "kind": if meta.is_dir() { "directory" } else { "file" },
                        "sizeBytes": meta.len(),
                    }));
                }
            }
            Ok(json!({ "resolved": resolved }))
        }
        "projects.createHtmlPreviewGrant" | "projects.createLocalFilePreviewGrant" => {
            Ok(json!({ "grant": uuid::Uuid::new_v4().to_string() }))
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
            Ok(json!({ "ok": true, "editor": bin, "path": target }))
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
            Ok(json!({ "ok": true }))
        }
        "git.createBranch" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let branch = req_str(&payload, "branch")?;
            let start = payload.get("startPoint").and_then(Value::as_str);
            saint_git::git_create_branch(cwd, branch, start).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "branch": branch }))
        }
        "git.checkout" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let branch = req_str(&payload, "branch")?;
            saint_git::git_checkout(cwd, branch).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "branch": branch }))
        }
        "git.pull" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let out = saint_git::git_pull(cwd).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "status": "ok", "output": out }))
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
            let rel = req_str(&payload, "relativePath")?;
            let line = payload.get("line").and_then(Value::as_u64).unwrap_or(1) as u32;
            let out = saint_git::git_blame_line(cwd, rel, line).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "raw": out }))
        }
        "git.stashInfo" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let entries = saint_git::git_stash_list(cwd).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "entries": entries, "count": entries.len() }))
        }
        "git.stashDrop" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let stash_ref = payload.get("stashRef").and_then(Value::as_str);
            saint_git::git_stash_drop(cwd, stash_ref).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "ok": true }))
        }
        "git.stashAndCheckout" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let branch = req_str(&payload, "branch")?;
            let _ = saint_git::git_stash_push(cwd, Some("saint-auto-stash"));
            saint_git::git_checkout(cwd, branch).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "branch": branch }))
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
            Ok(json!({ "ok": true }))
        }
        "git.removeIndexLock" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let removed = saint_git::git_remove_index_lock(cwd).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "removed": removed }))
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
        "gitLabAuth.status" => {
            let has_gitlab_login =
                saint_providers::generic_cli::find_binary_on_path("gitlab-login");
            let has_glab = saint_providers::generic_cli::find_binary_on_path("glab");
            let available = has_gitlab_login || has_glab;
            let out = if has_glab {
                tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    tokio::process::Command::new("glab")
                        .args(["auth", "status"])
                        .output(),
                )
                .await
                .ok()
                .and_then(Result::ok)
            } else {
                None
            };
            let authenticated = out.as_ref().is_some_and(|o| o.status.success());
            let status_text = out.as_ref().and_then(|o| {
                let s = String::from_utf8_lossy(&o.stdout);
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    let e = String::from_utf8_lossy(&o.stderr);
                    let et = e.trim();
                    if et.is_empty() { None } else { Some(et.to_string()) }
                } else {
                    Some(trimmed.to_string())
                }
            });
            Ok(json!({
                "available": available,
                "authenticated": authenticated,
                "expired": false,
                "expiresAt": Value::Null,
                "gitlabUrl": Value::Null,
                "statusText": status_text,
                "pendingFlow": Value::Null,
                "lastError": Value::Null,
            }))
        }
        "gitLabAuth.logout" => {
            let out = tokio::process::Command::new("glab")
                .args(["auth", "logout"])
                .output()
                .await
                .map_err(|e| RpcError::new(format!("Failed to execute glab: {e}")))?;
            Ok(json!({ "loggedOut": out.status.success() }))
        }
        "gitLabAuth.startLogin" => {
            let hostname = payload
                .get("hostname")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("gitlab.com");
            let status = tokio::process::Command::new("glab")
                .args(["auth", "status", "--hostname", hostname])
                .output()
                .await
                .map_err(|e| RpcError::new(format!("glab CLI not available: {e}")))?;
            Ok(json!({
                "authenticated": status.status.success(),
                "hostname": hostname,
            }))
        }
        "gitLabAuth.cancelLogin" => Ok(json!({ "cancelled": true })),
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
            let key = payload
                .get("key")
                .or_else(|| payload.get("url"))
                .and_then(Value::as_str)
                .unwrap_or("default");
            let settings: Value = std::fs::read_to_string(&state.config.settings_path)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_else(|| json!({}));
            let enabled = settings
                .pointer(&format!("/prAutoFix/{key}"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(json!({ "enabled": enabled }))
        }
        "pullRequests.setAutoFix" => {
            let key = payload
                .get("key")
                .or_else(|| payload.get("url"))
                .and_then(Value::as_str)
                .unwrap_or("default");
            let enabled = payload.get("enabled").and_then(Value::as_bool).unwrap_or(false);
            let mut settings: Value = std::fs::read_to_string(&state.config.settings_path)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_else(|| json!({}));
            if let Some(obj) = settings.as_object_mut() {
                let entry = obj.entry("prAutoFix").or_insert_with(|| json!({}));
                if let Some(map) = entry.as_object_mut() {
                    map.insert(key.to_string(), json!(enabled));
                }
            }
            if let Ok(raw) = serde_json::to_string_pretty(&settings) {
                let _ = std::fs::write(&state.config.settings_path, raw);
            }
            Ok(json!({ "enabled": enabled }))
        }
        other => Err(RpcError::with_code(
            format!("Unsupported project/git RPC: {other}"),
            "METHOD_NOT_FOUND",
        )),
    }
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
