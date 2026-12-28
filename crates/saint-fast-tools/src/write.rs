// FILE: write.rs
// Purpose: Atomic workspace-confined file creation / full write with symlink
//          escape protection, optional overwrite/ETag conflict guard, and syntax check.
// Layer: Native Fast Tools subsystem

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

use super::hashline::{compute_file_etag, is_likely_binary_bytes, split_file_text};
use super::paths::{
    is_contained_path, lock_workspace_writes, normalize_workspace_path, write_workspace_file_atomic,
};
use super::syntax::check_syntax_text;
use super::{FastToolsError, FastToolsSyntaxResult, FAST_TOOLS_MAX_WRITE_BYTES};

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FastToolsWriteFileRequest {
    pub cwd: String,
    pub path: String,
    pub content: String,
    pub overwrite: Option<bool>,
    pub create_dirs: Option<bool>,
    pub etag: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum FastToolsWriteFileResponse {
    Applied {
        ok: bool,
        path: String,
        created: bool,
        #[serde(rename = "bytesWritten")]
        bytes_written: usize,
        #[serde(rename = "totalLines")]
        total_lines: usize,
        #[serde(rename = "newEtag")]
        new_etag: String,
        syntax: FastToolsSyntaxResult,
    },
    Conflict {
        ok: bool,
        conflict: bool,
        path: String,
        #[serde(rename = "currentEtag")]
        current_etag: String,
        reason: String,
    },
}

fn verify_nearest_existing_ancestor_contained(
    canonical_root: &Path,
    target: &Path,
    relative_path: &str,
) -> Result<(), FastToolsError> {
    let mut cursor: Option<&Path> = target.parent();
    while let Some(dir) = cursor {
        if dir.exists() {
            let real_ancestor = fs::canonicalize(dir).map_err(|err| {
                FastToolsError::new(
                    "internal",
                    format!("Unable to resolve parent of \"{relative_path}\": {err}"),
                )
            })?;
            if !is_contained_path(canonical_root, &real_ancestor) {
                return Err(FastToolsError::new(
                    "escapes_workspace",
                    format!("Path \"{relative_path}\" resolves outside the thread workspace."),
                ));
            }
            return Ok(());
        }
        if dir == canonical_root {
            return Ok(());
        }
        cursor = dir.parent();
    }
    Err(FastToolsError::new(
        "escapes_workspace",
        format!("Path \"{relative_path}\" escapes the thread workspace."),
    ))
}

pub fn execute_write_file(
    request: &FastToolsWriteFileRequest,
) -> Result<FastToolsWriteFileResponse, FastToolsError> {
    let relative_path = normalize_workspace_path(&request.path)?;
    let bytes = request.content.as_bytes();
    if bytes.len() > FAST_TOOLS_MAX_WRITE_BYTES {
        return Err(FastToolsError::new(
            "file_too_large",
            format!(
                "Content for \"{relative_path}\" is {} bytes (limit {FAST_TOOLS_MAX_WRITE_BYTES} bytes).",
                bytes.len()
            ),
        ));
    }
    if is_likely_binary_bytes(bytes) {
        return Err(FastToolsError::new(
            "binary_file",
            format!("Content for \"{relative_path}\" appears to be binary."),
        ));
    }

    let canonical_root = fs::canonicalize(&request.cwd).map_err(|_| {
        FastToolsError::new(
            "not_found",
            format!("Workspace root \"{}\" does not exist.", request.cwd),
        )
    })?;

    let mut candidate = PathBuf::from(&canonical_root);
    for segment in relative_path.split('/') {
        candidate.push(segment);
    }

    verify_nearest_existing_ancestor_contained(&canonical_root, &candidate, &relative_path)?;

    let writing = lock_workspace_writes();
    let mut existed = false;
    #[cfg(unix)]
    let mut existing_mode: Option<u32> = None;
    #[cfg(not(unix))]
    let existing_mode: Option<u32> = None;

    let write_target = match fs::symlink_metadata(&candidate) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                let real_target = fs::canonicalize(&candidate).map_err(|_| {
                    FastToolsError::new(
                        "escapes_workspace",
                        format!("Path \"{relative_path}\" is a broken or escaping symlink."),
                    )
                })?;
                if !is_contained_path(&canonical_root, &real_target) {
                    return Err(FastToolsError::new(
                        "escapes_workspace",
                        format!("Path \"{relative_path}\" resolves outside the thread workspace."),
                    ));
                }
                let target_meta = fs::metadata(&real_target).map_err(|err| {
                    FastToolsError::new(
                        "not_found",
                        format!("Unable to stat \"{relative_path}\": {err}"),
                    )
                })?;
                if !target_meta.is_file() {
                    return Err(FastToolsError::new(
                        "invalid_input",
                        format!("Path \"{relative_path}\" is not a regular file."),
                    ));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    existing_mode = Some(target_meta.permissions().mode());
                }
                existed = true;
                real_target
            } else if !meta.is_file() {
                return Err(FastToolsError::new(
                    "invalid_input",
                    format!("Path \"{relative_path}\" is not a regular file."),
                ));
            } else {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    existing_mode = Some(meta.permissions().mode());
                }
                existed = true;
                candidate.clone()
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => candidate.clone(),
        Err(err) => {
            return Err(FastToolsError::new(
                "internal",
                format!("Unable to inspect \"{relative_path}\": {err}"),
            ));
        }
    };

    if existed {
        let current_bytes = fs::read(&write_target).map_err(|err| {
            FastToolsError::new(
                "not_found",
                format!("Unable to read existing \"{relative_path}\": {err}"),
            )
        })?;
        let current_etag = compute_file_etag(&current_bytes);
        if let Some(expected_etag) = request.etag.as_deref() {
            if expected_etag != current_etag {
                return Ok(FastToolsWriteFileResponse::Conflict {
                    ok: false,
                    conflict: true,
                    path: relative_path.clone(),
                    current_etag: current_etag.clone(),
                    reason: format!(
                        "File \"{relative_path}\" changed on disk (expected ETag {expected_etag}, current {current_etag})."
                    ),
                });
            }
        } else if request.overwrite != Some(true) {
            return Ok(FastToolsWriteFileResponse::Conflict {
                ok: false,
                conflict: true,
                path: relative_path.clone(),
                current_etag,
                reason: format!(
                    "File \"{relative_path}\" already exists; pass overwrite:true to replace it or use saint_patch_lines/saint_patch_symbol for targeted edits."
                ),
            });
        }
    } else if let Some(parent) = write_target.parent() {
        if !parent.exists() {
            if request.create_dirs == Some(false) {
                return Err(FastToolsError::new(
                    "not_found",
                    format!("Parent directory for \"{relative_path}\" does not exist."),
                ));
            }
            fs::create_dir_all(parent).map_err(|err| {
                FastToolsError::new(
                    "write_failed",
                    format!("Failed to create parent directory for \"{relative_path}\": {err}"),
                )
            })?;
            let real_parent = fs::canonicalize(parent).map_err(|err| {
                FastToolsError::new(
                    "internal",
                    format!("Unable to verify created parent for \"{relative_path}\": {err}"),
                )
            })?;
            if !is_contained_path(&canonical_root, &real_parent) {
                return Err(FastToolsError::new(
                    "escapes_workspace",
                    format!("Parent directory for \"{relative_path}\" escapes workspace."),
                ));
            }
        }
    }

    write_workspace_file_atomic(&write_target, bytes, existing_mode)?;
    drop(writing);
    let new_etag = compute_file_etag(bytes);
    let total_lines = split_file_text(&request.content).lines.len();
    let syntax = check_syntax_text(&relative_path, &request.content);

    Ok(FastToolsWriteFileResponse::Applied {
        ok: true,
        path: relative_path,
        created: !existed,
        bytes_written: bytes.len(),
        total_lines,
        new_etag,
        syntax,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn creates_nested_file_blocks_overwrite_by_default_and_honors_etag() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "saint-write-test-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let cwd = dir.to_string_lossy().into_owned();

        let created = execute_write_file(&FastToolsWriteFileRequest {
            cwd: cwd.clone(),
            path: "src/new_mod/item.ts".to_string(),
            content: "export const value = 1;\n".to_string(),
            overwrite: None,
            create_dirs: None,
            etag: None,
        })
        .unwrap();
        let first_etag = match created {
            FastToolsWriteFileResponse::Applied {
                ok,
                created,
                new_etag,
                total_lines,
                ..
            } => {
                assert!(ok);
                assert!(created);
                assert_eq!(total_lines, 1);
                new_etag
            }
            _ => panic!("expected applied"),
        };

        // Second write without overwrite returns conflict
        let conflict = execute_write_file(&FastToolsWriteFileRequest {
            cwd: cwd.clone(),
            path: "src/new_mod/item.ts".to_string(),
            content: "export const value = 2;\n".to_string(),
            overwrite: None,
            create_dirs: None,
            etag: None,
        })
        .unwrap();
        assert!(matches!(
            conflict,
            FastToolsWriteFileResponse::Conflict { conflict: true, .. }
        ));

        // Matching ETag allows optimistic replace
        let updated = execute_write_file(&FastToolsWriteFileRequest {
            cwd,
            path: "src/new_mod/item.ts".to_string(),
            content: "export const value = 2;\n".to_string(),
            overwrite: None,
            create_dirs: None,
            etag: Some(first_etag),
        })
        .unwrap();
        assert!(matches!(
            updated,
            FastToolsWriteFileResponse::Applied {
                ok: true,
                created: false,
                ..
            }
        ));

        let _ = fs::remove_dir_all(&dir);
    }
}
