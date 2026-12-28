// FILE: replace.rs
// Purpose: Atomic multi-file literal/regex search-and-replace across a workspace
//          with mandatory maxFiles guard, optional expectedMatches assertion,
//          dryRun preview default, and full rollback on partial write failure.
// Layer: Native Fast Tools subsystem

use regex::{NoExpand, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

use super::hashline::is_likely_binary_bytes;
use super::paths::{lock_workspace_writes, write_workspace_file_atomic};
use super::search::walk_workspace_files;
use super::{FastToolsError, FAST_TOOLS_MAX_REPLACE_FILES};

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FastToolsReplaceInFilesRequest {
    pub cwd: String,
    pub pattern: String,
    pub regex: Option<bool>,
    pub case_sensitive: Option<bool>,
    pub replacement: String,
    pub glob: Option<String>,
    pub max_files: usize,
    pub expected_matches: Option<usize>,
    pub dry_run: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FastToolsReplaceFileSummary {
    pub path: String,
    pub matches: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum FastToolsReplaceInFilesResponse {
    Applied {
        ok: bool,
        #[serde(rename = "dryRun")]
        dry_run: bool,
        #[serde(rename = "totalMatches")]
        total_matches: usize,
        #[serde(rename = "filesChanged")]
        files_changed: usize,
        files: Vec<FastToolsReplaceFileSummary>,
    },
    Rejected {
        ok: bool,
        #[serde(rename = "dryRun")]
        dry_run: bool,
        reason: String,
        message: String,
        #[serde(rename = "totalMatches")]
        total_matches: usize,
        #[serde(rename = "filesChanged")]
        files_changed: usize,
        #[serde(rename = "maxFiles")]
        max_files: usize,
        #[serde(rename = "expectedMatches", skip_serializing_if = "Option::is_none")]
        expected_matches: Option<usize>,
        files: Vec<FastToolsReplaceFileSummary>,
    },
}

struct PlannedReplace {
    relative_path: String,
    absolute_path: PathBuf,
    #[cfg(unix)]
    mode: u32,
    original_bytes: Vec<u8>,
    next_bytes: Vec<u8>,
    matches: usize,
    sample: Option<String>,
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

pub fn execute_replace_in_files(
    request: &FastToolsReplaceInFilesRequest,
) -> Result<FastToolsReplaceInFilesResponse, FastToolsError> {
    if request.pattern.is_empty() {
        return Err(FastToolsError::new("invalid_input", "Replace pattern cannot be empty."));
    }
    if request.max_files == 0 || request.max_files > FAST_TOOLS_MAX_REPLACE_FILES {
        return Err(FastToolsError::new(
            "invalid_input",
            format!("maxFiles must be between 1 and {FAST_TOOLS_MAX_REPLACE_FILES}."),
        ));
    }

    let dry_run = request.dry_run.unwrap_or(true);
    let is_regex = request.regex.unwrap_or(false);
    let case_sensitive = request.case_sensitive.unwrap_or(true);

    let pattern_source = if is_regex {
        request.pattern.clone()
    } else {
        regex::escape(&request.pattern)
    };
    let compiled = RegexBuilder::new(&pattern_source)
        .case_insensitive(!case_sensitive)
        .build()
        .map_err(|err| FastToolsError::new("invalid_input", format!("Invalid replace pattern: {err}")))?;

    let (_, files) = walk_workspace_files(&request.cwd, request.glob.as_deref())?;
    let mut planned = Vec::new();
    let mut total_matches = 0usize;

    for file in files {
        let Ok(original_bytes) = fs::read(&file.absolute_path) else {
            continue;
        };
        if is_likely_binary_bytes(&original_bytes) {
            continue;
        }
        let Ok(original_text) = String::from_utf8(original_bytes.clone()) else {
            continue;
        };

        let mut match_count = 0usize;
        let mut first_span: Option<(usize, usize, String)> = None;
        let mut next_text = String::with_capacity(original_text.len());
        let mut last_end = 0usize;

        for caps in compiled.captures_iter(&original_text) {
            let Some(m) = caps.get(0) else {
                continue;
            };
            match_count += 1;
            let mut expanded = String::new();
            if is_regex {
                caps.expand(&request.replacement, &mut expanded);
            } else {
                let _ = NoExpand(&request.replacement);
                expanded.push_str(&request.replacement);
            }
            if first_span.is_none() {
                first_span = Some((m.start(), m.end(), expanded.clone()));
            }
            next_text.push_str(&original_text[last_end..m.start()]);
            next_text.push_str(&expanded);
            last_end = m.end();
        }
        if match_count == 0 {
            continue;
        }
        next_text.push_str(&original_text[last_end..]);
        total_matches += match_count;

        let sample = first_span.map(|(start, end, replaced)| {
            let ls = original_text[..start]
                .rfind('\n')
                .map(|i| i + 1)
                .unwrap_or(0);
            let le = original_text[start..]
                .find('\n')
                .map(|i| start + i)
                .unwrap_or(original_text.len());
            let raw_line = original_text[ls..le].trim_end_matches('\r');
            let rel_start = start - ls;
            let rel_end = (end - ls).min(raw_line.len());
            let replaced_line = format!(
                "{}{}{}",
                &raw_line[..rel_start],
                replaced,
                &raw_line[rel_end..]
            );
            format!(
                "- {} => + {}",
                truncate_chars(raw_line.trim(), 100),
                truncate_chars(replaced_line.trim(), 100)
            )
        });

        planned.push(PlannedReplace {
            relative_path: file.relative_path,
            absolute_path: file.absolute_path,
            #[cfg(unix)]
            mode: file.mode,
            original_bytes,
            next_bytes: next_text.into_bytes(),
            matches: match_count,
            sample,
        });
    }

    let summaries: Vec<FastToolsReplaceFileSummary> = planned
        .iter()
        .map(|item| FastToolsReplaceFileSummary {
            path: item.relative_path.clone(),
            matches: item.matches,
            sample: item.sample.clone(),
        })
        .collect();

    if planned.len() > request.max_files {
        return Ok(FastToolsReplaceInFilesResponse::Rejected {
            ok: false,
            dry_run,
            reason: "max_files_exceeded".to_string(),
            message: format!(
                "Matched {} files, exceeding maxFiles={}. Nothing was written.",
                planned.len(),
                request.max_files
            ),
            total_matches,
            files_changed: planned.len(),
            max_files: request.max_files,
            expected_matches: request.expected_matches,
            files: summaries.into_iter().take(50).collect(),
        });
    }

    if let Some(expected) = request.expected_matches {
        if total_matches != expected {
            return Ok(FastToolsReplaceInFilesResponse::Rejected {
                ok: false,
                dry_run,
                reason: "expected_matches_mismatch".to_string(),
                message: format!(
                    "Expected {expected} matches, found {total_matches} across {} file(s). Nothing was written.",
                    planned.len()
                ),
                total_matches,
                files_changed: planned.len(),
                max_files: request.max_files,
                expected_matches: Some(expected),
                files: summaries,
            });
        }
    }

    if dry_run {
        return Ok(FastToolsReplaceInFilesResponse::Applied {
            ok: true,
            dry_run: true,
            total_matches,
            files_changed: planned.len(),
            files: summaries,
        });
    }

    // Searching a large workspace takes a while, so the files are checked again under the lock.
    let _writing = lock_workspace_writes();
    let changed = |item: &&PlannedReplace| {
        fs::read(&item.absolute_path).ok().as_ref() != Some(&item.original_bytes)
    };
    if let Some(item) = planned.iter().find(changed) {
        return Err(FastToolsError::new(
            "write_failed",
            format!(
                "File \"{}\" changed while the replacement was prepared. Nothing was written; retry.",
                item.relative_path
            ),
        ));
    }
    let mut written_indices: Vec<usize> = Vec::with_capacity(planned.len());
    for (idx, item) in planned.iter().enumerate() {
        #[cfg(unix)]
        let mode = Some(item.mode);
        #[cfg(not(unix))]
        let mode = None;

        if let Err(err) = write_workspace_file_atomic(&item.absolute_path, &item.next_bytes, mode) {
            for &prev_idx in written_indices.iter().rev() {
                let prev = &planned[prev_idx];
                #[cfg(unix)]
                let prev_mode = Some(prev.mode);
                #[cfg(not(unix))]
                let prev_mode = None;
                let _ = write_workspace_file_atomic(&prev.absolute_path, &prev.original_bytes, prev_mode);
            }
            return Err(FastToolsError::new(
                "write_failed",
                format!(
                    "Replace failed mid-way and was rolled back across {} file(s): {}",
                    written_indices.len(),
                    err.message
                ),
            ));
        }
        written_indices.push(idx);
    }

    Ok(FastToolsReplaceInFilesResponse::Applied {
        ok: true,
        dry_run: false,
        total_matches,
        files_changed: planned.len(),
        files: summaries,
    })
}
