// FILE: search.rs
// Purpose: Parallel gitignore-aware literal/regex workspace search using `ignore`,
//          `globset`, `grep-regex`, and `grep-matcher` with static glob prefix
//          narrowing, workspace containment, and deterministic hash-anchored output.
// Layer: Native Fast Tools subsystem

use globset::{GlobBuilder, GlobMatcher};
use grep_matcher::Matcher;
use grep_regex::RegexMatcherBuilder;
use ignore::{WalkBuilder, WalkState};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::hashline::{compute_line_hash, format_hash_line, is_likely_binary_bytes, split_file_text};
use super::paths::is_contained_path;
use super::read::enclosing_symbols;
use super::{
    FastToolsError, FAST_TOOLS_DEFAULT_SEARCH_LIMIT, FAST_TOOLS_MAX_FILE_BYTES,
    FAST_TOOLS_MAX_SEARCH_CONTEXT, FAST_TOOLS_MAX_SEARCH_LIMIT, FAST_TOOLS_MAX_SEARCH_LINE_CHARS,
};

fn clip_search_line(line: &str, match_byte_start: usize, max_chars: usize) -> String {
    let total_chars = line.chars().count();
    if total_chars <= max_chars {
        return line.to_string();
    }
    let chars: Vec<char> = line.chars().collect();
    let clamped_byte = match_byte_start.min(line.len());
    let hit_char = line[..clamped_byte].chars().count();
    let half = max_chars / 2;
    let start = hit_char.saturating_sub(half);
    let end = (start + max_chars).min(chars.len());
    let adjusted_start = end.saturating_sub(max_chars);
    let slice: String = chars[adjusted_start..end].iter().collect();
    let prefix = if adjusted_start > 0 { "…" } else { "" };
    let suffix = if end < chars.len() { "…" } else { "" };
    format!("{prefix}{slice}{suffix}")
}

const DEFAULT_IGNORED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".turbo",
    ".next",
    "dist",
    "build",
    "out",
    ".cache",
];

const MAX_SEARCH_FILES: usize = 15_000;
const MAX_ENCLOSING_SYMBOLS: usize = 40;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FastToolsSearchRequest {
    pub cwd: String,
    pub query: String,
    pub regex: Option<bool>,
    pub case_sensitive: Option<bool>,
    pub glob: Option<String>,
    pub context: Option<usize>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FastToolsSearchMatch {
    pub path: String,
    pub line: usize,
    pub hash: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FastToolsSearchResponse {
    pub matches: Vec<FastToolsSearchMatch>,
    /// By file, the functions and types the matches are in: `name 12-40`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub symbols: BTreeMap<String, Vec<String>>,
    pub total_matches: usize,
    pub truncated: bool,
    pub files_searched: usize,
}

#[derive(Debug, Clone)]
pub struct WalkedWorkspaceFile {
    pub relative_path: String,
    pub absolute_path: PathBuf,
    #[cfg(unix)]
    pub mode: u32,
}

pub fn compile_optional_glob(raw_glob: Option<&str>) -> Result<Option<GlobMatcher>, FastToolsError> {
    let Some(raw) = raw_glob.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let normalized = raw.replace('\\', "/");
    let normalized = normalized.strip_prefix("./").unwrap_or(&normalized);
    let glob = GlobBuilder::new(normalized)
        .literal_separator(true)
        .build()
        .map_err(|err| FastToolsError::new("invalid_input", format!("Invalid glob \"{raw}\": {err}")))?;
    Ok(Some(glob.compile_matcher()))
}

/// Extract a concrete non-wildcard directory prefix from a workspace-relative glob
/// (e.g. `apps/server/src/**/*.ts` -> `<root>/apps/server/src`) while preserving
/// containment and parent `.gitignore` files inside `canonical_root`.
fn resolve_glob_walk_root(canonical_root: &Path, raw_glob: Option<&str>) -> PathBuf {
    let Some(raw) = raw_glob.map(str::trim).filter(|s| !s.is_empty()) else {
        return canonical_root.to_path_buf();
    };
    let normalized = raw.replace('\\', "/");
    let normalized = normalized.strip_prefix("./").unwrap_or(&normalized);
    let segments: Vec<&str> = normalized.split('/').collect();
    if segments.len() <= 1 {
        return canonical_root.to_path_buf();
    }

    let mut candidate = canonical_root.to_path_buf();
    let mut advanced = false;
    // Never treat the last segment as a directory prefix (it may be a filename).
    for seg in &segments[..segments.len() - 1] {
        if seg.is_empty()
            || *seg == "."
            || *seg == ".."
            || *seg == ".git"
            || seg.contains(['*', '?', '[', ']', '{', '}'])
        {
            break;
        }
        let next = candidate.join(seg);
        if next.is_dir() {
            candidate = next;
            advanced = true;
        } else {
            break;
        }
    }
    if !advanced {
        return canonical_root.to_path_buf();
    }
    match fs::canonicalize(&candidate) {
        Ok(real) if is_contained_path(canonical_root, &real) => real,
        _ => canonical_root.to_path_buf(),
    }
}

fn configure_walk_builder(canonical_root: &Path, walk_root: &Path) -> WalkBuilder {
    let mut builder = WalkBuilder::new(walk_root);
    builder
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .parents(false)
        .require_git(false)
        .follow_links(false)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let Some(name) = entry.file_name().to_str() else {
                return true;
            };
            if name == ".git" {
                return false;
            }
            if entry.file_type().is_some_and(|ft| ft.is_dir())
                && DEFAULT_IGNORED_DIRS.contains(&name)
            {
                return false;
            }
            true
        });

    // When narrowing into a subdirectory of `canonical_root`, still honor ancestor
    // `.gitignore` files between `canonical_root` and `walk_root` without leaking
    // ignores from outside the workspace.
    if walk_root != canonical_root {
        let mut ancestors = Vec::new();
        let mut cursor = walk_root.parent();
        while let Some(dir) = cursor {
            ancestors.push(dir.to_path_buf());
            if dir == canonical_root {
                break;
            }
            cursor = dir.parent();
        }
        for dir in ancestors.into_iter().rev() {
            let gi = dir.join(".gitignore");
            if gi.is_file() {
                builder.add_ignore(gi);
            }
        }
    }

    builder
}

fn to_posix_relative(root: &Path, entry_path: &Path) -> Option<String> {
    let rel = entry_path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for component in rel.components() {
        let seg = component.as_os_str().to_str()?;
        parts.push(seg);
    }
    Some(parts.join("/"))
}

pub fn walk_workspace_files(
    cwd: &str,
    glob: Option<&str>,
) -> Result<(PathBuf, Vec<WalkedWorkspaceFile>), FastToolsError> {
    let canonical_root = fs::canonicalize(cwd).map_err(|_| {
        FastToolsError::new("not_found", format!("Workspace root \"{cwd}\" does not exist."))
    })?;
    let glob_matcher = compile_optional_glob(glob)?;
    let walk_root = resolve_glob_walk_root(&canonical_root, glob);
    let builder = configure_walk_builder(&canonical_root, &walk_root);

    let mut files = Vec::new();
    for entry_res in builder.build() {
        if files.len() >= MAX_SEARCH_FILES {
            break;
        }
        let Ok(entry) = entry_res else {
            continue;
        };
        if entry.depth() == 0 {
            continue;
        }
        let Some(ft) = entry.file_type() else {
            continue;
        };
        let entry_path = entry.path();
        let Some(rel_posix) = to_posix_relative(&canonical_root, entry_path) else {
            continue;
        };
        if let Some(ref matcher) = glob_matcher {
            if !matcher.is_match(&rel_posix) {
                continue;
            }
        }

        let resolved_abs = if ft.is_symlink() {
            let Ok(real) = fs::canonicalize(entry_path) else {
                continue;
            };
            if !is_contained_path(&canonical_root, &real) {
                continue;
            }
            real
        } else if ft.is_file() {
            entry_path.to_path_buf()
        } else {
            continue;
        };

        let Ok(meta) = fs::metadata(&resolved_abs) else {
            continue;
        };
        if !meta.is_file() || meta.len() > FAST_TOOLS_MAX_FILE_BYTES {
            continue;
        }

        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode()
        };

        files.push(WalkedWorkspaceFile {
            relative_path: rel_posix,
            absolute_path: resolved_abs,
            #[cfg(unix)]
            mode,
        });
    }

    files.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    Ok((canonical_root, files))
}

fn symbols_around(root: &Path, matches: &[FastToolsSearchMatch]) -> BTreeMap<String, Vec<String>> {
    let mut left = MAX_ENCLOSING_SYMBOLS;
    let mut symbols = BTreeMap::new();
    for of_file in matches.chunk_by(|a, b| a.path == b.path) {
        if left == 0 {
            break;
        }
        let path = &of_file[0].path;
        if super::syntax::detect_language(path).is_none() {
            continue;
        }
        let Ok(text) = fs::read_to_string(root.join(path)) else {
            continue;
        };
        let lines: Vec<usize> = of_file.iter().map(|found| found.line).collect();
        let mut around = enclosing_symbols(path, &text, &lines);
        around.truncate(left);
        left -= around.len();
        if !around.is_empty() {
            symbols.insert(path.clone(), around);
        }
    }
    symbols
}

pub fn execute_search(
    request: &FastToolsSearchRequest,
) -> Result<FastToolsSearchResponse, FastToolsError> {
    let query = request.query.trim();
    if query.is_empty() {
        return Err(FastToolsError::new("invalid_input", "Search query cannot be empty."));
    }
    let is_regex = request.regex.unwrap_or(false);
    let case_sensitive = request.case_sensitive.unwrap_or(true);
    let context = request
        .context
        .unwrap_or(0)
        .min(FAST_TOOLS_MAX_SEARCH_CONTEXT);
    let limit = request
        .limit
        .unwrap_or(FAST_TOOLS_DEFAULT_SEARCH_LIMIT)
        .clamp(1, FAST_TOOLS_MAX_SEARCH_LIMIT);

    let canonical_root = fs::canonicalize(&request.cwd).map_err(|_| {
        FastToolsError::new(
            "not_found",
            format!("Workspace root \"{}\" does not exist.", request.cwd),
        )
    })?;
    let glob_matcher = Arc::new(compile_optional_glob(request.glob.as_deref())?);
    let matcher = Arc::new(
        RegexMatcherBuilder::new()
            .fixed_strings(!is_regex)
            .case_insensitive(!case_sensitive)
            .build(query)
            .map_err(|err| {
                FastToolsError::new("invalid_input", format!("Invalid search pattern: {err}"))
            })?,
    );

    let walk_root = resolve_glob_walk_root(&canonical_root, request.glob.as_deref());
    let mut builder = configure_walk_builder(&canonical_root, &walk_root);
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 8))
        .unwrap_or(4);
    builder.threads(threads);

    let root_arc = Arc::new(canonical_root);
    let files_seen = Arc::new(AtomicUsize::new(0));
    let files_searched = Arc::new(AtomicUsize::new(0));
    let total_matches = Arc::new(AtomicUsize::new(0));
    let collected: Arc<Mutex<Vec<FastToolsSearchMatch>>> = Arc::new(Mutex::new(Vec::new()));

    builder.build_parallel().run(|| {
        let root = Arc::clone(&root_arc);
        let glob = Arc::clone(&glob_matcher);
        let matcher = Arc::clone(&matcher);
        let seen = Arc::clone(&files_seen);
        let searched = Arc::clone(&files_searched);
        let total = Arc::clone(&total_matches);
        let out = Arc::clone(&collected);

        Box::new(move |entry_res| {
            if seen.load(Ordering::Relaxed) >= MAX_SEARCH_FILES {
                return WalkState::Quit;
            }
            let Ok(entry) = entry_res else {
                return WalkState::Continue;
            };
            if entry.depth() == 0 {
                return WalkState::Continue;
            }
            let Some(ft) = entry.file_type() else {
                return WalkState::Continue;
            };
            let entry_path = entry.path();
            let Some(rel_posix) = to_posix_relative(&root, entry_path) else {
                return WalkState::Continue;
            };
            if let Some(ref g) = *glob {
                if !g.is_match(&rel_posix) {
                    return WalkState::Continue;
                }
            }

            let resolved_abs = if ft.is_symlink() {
                let Ok(real) = fs::canonicalize(entry_path) else {
                    return WalkState::Continue;
                };
                if !is_contained_path(&root, &real) {
                    return WalkState::Continue;
                }
                real
            } else if ft.is_file() {
                entry_path.to_path_buf()
            } else {
                return WalkState::Continue;
            };

            let Ok(meta) = fs::metadata(&resolved_abs) else {
                return WalkState::Continue;
            };
            if !meta.is_file() || meta.len() > FAST_TOOLS_MAX_FILE_BYTES {
                return WalkState::Continue;
            }
            if seen.fetch_add(1, Ordering::Relaxed) >= MAX_SEARCH_FILES {
                return WalkState::Quit;
            }

            let Ok(bytes) = fs::read(&resolved_abs) else {
                return WalkState::Continue;
            };
            if is_likely_binary_bytes(&bytes) {
                return WalkState::Continue;
            }
            let Ok(text) = String::from_utf8(bytes) else {
                return WalkState::Continue;
            };
            searched.fetch_add(1, Ordering::Relaxed);

            if !matcher.is_match(text.as_bytes()).unwrap_or(false) {
                return WalkState::Continue;
            }

            let split = split_file_text(&text);
            let mut local_matches = Vec::new();
            let mut local_count = 0usize;
            for (idx, line_text) in split.lines.iter().enumerate() {
                let Ok(Some(found)) = matcher.find(line_text.as_bytes()) else {
                    continue;
                };
                local_count += 1;
                let line_number = idx + 1;
                let before = if context > 0 && idx > 0 {
                    let start = idx.saturating_sub(context);
                    Some(
                        (start..idx)
                            .map(|b| format_hash_line(b + 1, &split.lines[b]))
                            .collect(),
                    )
                } else {
                    None
                };
                let after = if context > 0 && idx + 1 < split.lines.len() {
                    let end = (idx + context).min(split.lines.len() - 1);
                    Some(
                        ((idx + 1)..=end)
                            .map(|a| format_hash_line(a + 1, &split.lines[a]))
                            .collect(),
                    )
                } else {
                    None
                };
                local_matches.push(FastToolsSearchMatch {
                    path: rel_posix.clone(),
                    line: line_number,
                    hash: compute_line_hash(line_text),
                    text: clip_search_line(line_text, found.start(), FAST_TOOLS_MAX_SEARCH_LINE_CHARS),
                    before,
                    after,
                });
            }

            if local_count > 0 {
                total.fetch_add(local_count, Ordering::Relaxed);
                if let Ok(mut guard) = out.lock() {
                    guard.extend(local_matches);
                }
            }
            WalkState::Continue
        })
    });

    let mut matches = match Arc::try_unwrap(collected) {
        Ok(mutex) => mutex.into_inner().unwrap_or_default(),
        Err(arc) => arc.lock().map(|g| g.clone()).unwrap_or_default(),
    };
    matches.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.line.cmp(&b.line)));
    let total_count = total_matches.load(Ordering::Relaxed);
    let truncated = matches.len() > limit;
    if truncated {
        matches.truncate(limit);
    }

    let symbols = symbols_around(&root_arc, &matches);
    Ok(FastToolsSearchResponse {
        matches,
        symbols,
        total_matches: total_count,
        truncated,
        files_searched: files_searched.load(Ordering::Relaxed),
    })
}
