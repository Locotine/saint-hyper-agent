// FILE: paths.rs
// Purpose: Workspace path containment (canonicalize + symlink escape blocking),
//          binary/size guards, and atomic file writes with Windows transient retries.
// Layer: Native Fast Tools subsystem

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
#[cfg(windows)]
#[cfg(windows)]
use std::time::Duration;
use uuid::Uuid;

use super::hashline::is_likely_binary_bytes;
use super::{FastToolsError, FAST_TOOLS_MAX_FILE_BYTES};

fn is_windows_drive_absolute(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

pub fn normalize_workspace_path(raw: &str) -> Result<String, FastToolsError> {
    let mut trimmed = raw.trim().replace('\\', "/");
    if let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest.to_string();
    }
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.starts_with('/')
        || is_windows_drive_absolute(&trimmed)
        || trimmed
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == ".." || is_git(seg))
    {
        return Err(FastToolsError::new(
            "escapes_workspace",
            format!("Expected a safe workspace-relative file path, received \"{raw}\"."),
        ));
    }
    Ok(trimmed)
}

/// Windows and macOS find the folder under any spelling.
fn is_git(name: &str) -> bool {
    name.eq_ignore_ascii_case(".git")
}

/// Whether a path without links is below the root and not in a `.git` folder there.
pub fn is_contained_path(canonical_root: &Path, candidate: &Path) -> bool {
    candidate
        .strip_prefix(canonical_root)
        .is_ok_and(|inner| !inner.components().any(|part| part.as_os_str().to_str().is_some_and(is_git)))
}

#[derive(Debug, Clone)]
pub struct ResolvedWorkspaceFile {
    pub relative_path: String,
    pub absolute_path: PathBuf,
    #[cfg(unix)]
    pub mode: u32,
}

pub fn resolve_existing_workspace_file(
    cwd: &str,
    raw_path: &str,
    max_bytes: u64,
) -> Result<ResolvedWorkspaceFile, FastToolsError> {
    let relative_path = normalize_workspace_path(raw_path)?;
    let canonical_root = fs::canonicalize(cwd)
        .map_err(|_| FastToolsError::new("not_found", format!("Workspace root \"{cwd}\" does not exist.")))?;

    let mut candidate = canonical_root.clone();
    for segment in relative_path.split('/') {
        candidate.push(segment);
    }

    let real_file = fs::canonicalize(&candidate).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            FastToolsError::new("not_found", format!("File \"{relative_path}\" does not exist."))
        } else {
            FastToolsError::new(
                "internal",
                format!("Unable to resolve \"{relative_path}\": {err}"),
            )
        }
    })?;

    if !is_contained_path(&canonical_root, &real_file) {
        return Err(FastToolsError::new(
            "escapes_workspace",
            format!("Path \"{relative_path}\" resolves outside the thread workspace."),
        ));
    }

    let meta = fs::metadata(&real_file).map_err(|err| {
        FastToolsError::new(
            "not_found",
            format!("Unable to stat \"{relative_path}\": {err}"),
        )
    })?;
    if !meta.is_file() {
        return Err(FastToolsError::new(
            "invalid_input",
            format!("Path \"{relative_path}\" is not a regular file."),
        ));
    }
    if meta.len() > max_bytes {
        return Err(FastToolsError::new(
            "file_too_large",
            format!(
                "File \"{relative_path}\" is {} bytes (limit {max_bytes} bytes).",
                meta.len()
            ),
        ));
    }

    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode()
    };

    Ok(ResolvedWorkspaceFile {
        relative_path,
        absolute_path: real_file,
        #[cfg(unix)]
        mode,
    })
}

pub struct WorkspaceTextFile {
    pub file: ResolvedWorkspaceFile,
    pub bytes: Vec<u8>,
    pub text: String,
}

pub fn read_workspace_text_file(cwd: &str, raw_path: &str) -> Result<WorkspaceTextFile, FastToolsError> {
    let file = resolve_existing_workspace_file(cwd, raw_path, FAST_TOOLS_MAX_FILE_BYTES)?;
    let bytes = fs::read(&file.absolute_path).map_err(|err| {
        FastToolsError::new(
            "not_found",
            format!("Unable to read \"{}\": {err}", file.relative_path),
        )
    })?;
    if is_likely_binary_bytes(&bytes) {
        return Err(FastToolsError::new(
            "binary_file",
            format!("File \"{}\" appears to be binary.", file.relative_path),
        ));
    }
    let text = String::from_utf8(bytes.clone()).map_err(|_| {
        FastToolsError::new(
            "binary_file",
            format!("File \"{}\" is not valid UTF-8.", file.relative_path),
        )
    })?;
    Ok(WorkspaceTextFile { file, bytes, text })
}

/// Held from checking a file's version until its new contents are written, by everything in this
/// process that saves workspace files. Otherwise two saves of the same version both pass the check
/// and the first one is lost.
pub fn lock_workspace_writes() -> MutexGuard<'static, ()> {
    static WRITES: Mutex<()> = Mutex::new(());
    WRITES.lock().unwrap_or_else(PoisonError::into_inner)
}
pub fn write_workspace_file_atomic(
    target: &Path,
    bytes: &[u8],
    #[cfg(unix)] mode: Option<u32>,
    #[cfg(not(unix))] _mode: Option<u32>,
) -> Result<(), FastToolsError> {
    let parent = target.parent().ok_or_else(|| {
        FastToolsError::new("write_failed", format!("Target path has no parent: {}", target.display()))
    })?;
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let temp_path = parent.join(format!("{file_name}.saint-{}.tmp", Uuid::new_v4().simple()));

    let write_res = (|| -> std::io::Result<()> {
        let mut handle = fs::File::create(&temp_path)?;
        handle.write_all(bytes)?;
        handle.flush()?;
        #[cfg(unix)]
        if let Some(m) = mode {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&temp_path, fs::Permissions::from_mode(m))?;
        }
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp_path);
        return Err(FastToolsError::new(
            "write_failed",
            format!("Failed to stage atomic write for {}: {err}", target.display()),
        ));
    }

    #[cfg(not(windows))]
    {
        if let Err(err) = fs::rename(&temp_path, target) {
            let _ = fs::remove_file(&temp_path);
            return Err(FastToolsError::new(
                "write_failed",
                format!("Failed to replace {}: {err}", target.display()),
            ));
        }
        Ok(())
    }

    #[cfg(windows)]
    {
        let mut last_err = None;
        for attempt in 0..6u64 {
            match fs::rename(&temp_path, target) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    let retryable = matches!(
                        err.kind(),
                        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::WouldBlock
                    ) || matches!(err.raw_os_error(), Some(5) | Some(32) | Some(33));
                    if retryable && attempt < 5 {
                        last_err = Some(err);
                        std::thread::sleep(Duration::from_millis(15 * (attempt + 1)));
                        continue;
                    }
                    last_err = Some(err);
                    break;
                }
            }
        }

        let _ = fs::remove_file(&temp_path);
        Err(FastToolsError::new(
            "write_failed",
            format!(
                "Failed to replace {}: {}",
                target.display(),
                last_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "unknown rename error".to_string())
            ),
        ))
    }
}
