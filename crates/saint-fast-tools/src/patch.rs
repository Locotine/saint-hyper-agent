// FILE: patch.rs
// Purpose: Anchor-based multi-hunk in-place line patcher with optimistic ETag
//          locking, fresh ±5-line stale anchor windows, bottom-to-top apply,
//          EOL/BOM preservation, atomic write, and sub-2ms post-patch syntax check.
// Layer: Native Fast Tools subsystem

use serde::{Deserialize, Serialize};

use super::hashline::{
    compute_file_etag, compute_line_hash, format_hash_line, join_file_text, parse_anchor,
    split_file_text, SplitFileText,
};
use super::paths::{lock_workspace_writes, read_workspace_text_file, write_workspace_file_atomic};
use super::syntax::check_syntax_text;
use super::{
    FastToolsAnchorWindow, FastToolsError, FastToolsSyntaxResult, FAST_TOOLS_MAX_EDITS_PER_PATCH,
};

const STALE_WINDOW_RADIUS: usize = 5;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FastToolsLineEditInput {
    pub start: Option<String>,
    pub end: Option<String>,
    /// Text that occurs once in the file, in place of anchors.
    pub old: Option<String>,
    pub after: Option<String>,
    pub before: Option<String>,
    pub content: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FastToolsPatchLinesRequest {
    pub cwd: String,
    pub path: String,
    pub etag: Option<String>,
    pub edits: Vec<FastToolsLineEditInput>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum FastToolsPatchLinesResponse {
    Applied {
        ok: bool,
        path: String,
        #[serde(rename = "hunksApplied")]
        hunks_applied: usize,
        #[serde(rename = "linesAdded")]
        lines_added: usize,
        #[serde(rename = "linesRemoved")]
        lines_removed: usize,
        #[serde(rename = "previousEtag")]
        previous_etag: String,
        #[serde(rename = "newEtag")]
        new_etag: String,
        syntax: FastToolsSyntaxResult,
    },
    Stale {
        ok: bool,
        stale: bool,
        path: String,
        #[serde(rename = "currentEtag")]
        current_etag: String,
        reason: String,
        windows: Vec<FastToolsAnchorWindow>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineOpKind {
    InsertBefore = 0,
    Replace = 1,
    InsertAfter = 2,
}

#[derive(Debug, Clone)]
struct NormalizedLineOp {
    kind: LineOpKind,
    start_line: usize,
    end_line: usize,
    new_lines: Vec<String>,
    order_index: usize,
}

fn split_edit_replacement_lines(content: &str, is_replace: bool) -> Vec<String> {
    if content.is_empty() {
        return if is_replace {
            Vec::new()
        } else {
            vec![String::new()]
        };
    }
    let normalized = content.replace("\r\n", "\n");
    let trimmed = normalized.strip_suffix('\n').unwrap_or(&normalized);
    trimmed.split('\n').map(String::from).collect()
}

fn build_fresh_window(
    lines: &[String],
    anchor: &str,
    center_line: usize,
    reason: String,
) -> FastToolsAnchorWindow {
    if lines.is_empty() {
        return FastToolsAnchorWindow {
            anchor: anchor.to_string(),
            reason,
            start_line: 0,
            end_line: 0,
            lines: Vec::new(),
        };
    }
    let clamped = center_line.clamp(1, lines.len());
    let start_line = clamped.saturating_sub(STALE_WINDOW_RADIUS).max(1);
    let end_line = (clamped + STALE_WINDOW_RADIUS).min(lines.len());
    let window_lines = (start_line..=end_line)
        .map(|line| format_hash_line(line, &lines[line - 1]))
        .collect();
    FastToolsAnchorWindow {
        anchor: anchor.to_string(),
        reason,
        start_line,
        end_line,
        lines: window_lines,
    }
}

fn check_anchor(
    lines: &[String],
    anchor: &str,
    allow_zero: bool,
) -> Result<(usize, Option<FastToolsAnchorWindow>), FastToolsError> {
    let parsed = parse_anchor(anchor).ok_or_else(|| {
        FastToolsError::new(
            "invalid_input",
            format!("Malformed anchor \"{anchor}\". Copy the text before \"|\" from saint_code_read, for example \"42#a3\" for line 42."),
        )
    })?;
    if parsed.line == 0 {
        if allow_zero && parsed.hash == "00" {
            return Ok((0, None));
        }
        return Ok((
            0,
            Some(build_fresh_window(
                lines,
                anchor,
                1,
                "Anchor \"0#00\" is only valid for `after` (prepend).".to_string(),
            )),
        ));
    }
    if parsed.line > lines.len() {
        return Ok((
            parsed.line,
            Some(build_fresh_window(
                lines,
                anchor,
                lines.len(),
                format!(
                    "Line {} is out of range (file has {} lines).",
                    parsed.line,
                    lines.len()
                ),
            )),
        ));
    }
    let actual_hash = compute_line_hash(&lines[parsed.line - 1]);
    if actual_hash != parsed.hash {
        return Ok((
            parsed.line,
            Some(build_fresh_window(
                lines,
                anchor,
                parsed.line,
                format!(
                    "Anchor {anchor} is stale (current hash at line {} is {}#{actual_hash}).",
                    parsed.line, parsed.line
                ),
            )),
        ));
    }
    Ok((parsed.line, None))
}

/// The lines that `old` touches and what they become. `old` may start and end inside a line. When
/// it is not there exactly once, the lines around the likeliest place.
fn find_text(
    lines: &[String],
    old: &str,
    content: &str,
) -> Result<(usize, usize, Vec<String>), FastToolsAnchorWindow> {
    let text = lines.join("\n");
    let normalized = old.replace("\r\n", "\n");
    let (wanted, whole_lines) = match normalized.strip_suffix('\n') {
        Some(wanted) if !wanted.is_empty() => (wanted, true),
        _ => (normalized.as_str(), false),
    };
    let line_at = |at: usize| text[..at].matches('\n').count() + 1;
    let found: Vec<usize> = text.match_indices(wanted).map(|(at, _)| at).collect();
    let [at] = found[..] else {
        let label: String = wanted.lines().next().unwrap_or_default().chars().take(60).collect();
        let first = wanted.lines().map(str::trim).find(|line| !line.is_empty());
        let (line, reason) = match found.first() {
            Some(first) => {
                let places: Vec<String> =
                    found.iter().take(5).map(|at| line_at(*at).to_string()).collect();
                let places = places.join(", ");
                (line_at(*first), format!("This text occurs {} times, at lines {places}. Add a line next to it, or use anchors.", found.len()))
            }
            None => (
                lines.iter().position(|line| Some(line.trim()) == first).map_or(1, |at| at + 1),
                "This text is not in the file. Copy it exactly, or use the anchors of these lines.".to_string(),
            ),
        };
        return Err(build_fresh_window(lines, &label, line, reason));
    };
    let end = at + wanted.len();
    let line_start = text[..at].rfind('\n').map_or(0, |before| before + 1);
    let line_end = text[end..].find('\n').map_or(text.len(), |after| end + after);
    let content = content.replace("\r\n", "\n");
    let content = match content.strip_suffix('\n') {
        Some(content) if whole_lines || end == line_end => content,
        _ => content.as_str(),
    };
    let next = format!("{}{content}{}", &text[line_start..at], &text[end..line_end]);
    let next = match next.is_empty() {
        true => Vec::new(),
        false => next.split('\n').map(String::from).collect(),
    };
    Ok((line_at(at), line_at(end), next))
}

fn assert_non_overlapping(ops: &[NormalizedLineOp]) -> Result<(), FastToolsError> {
    let mut replaces: Vec<&NormalizedLineOp> = ops
        .iter()
        .filter(|op| op.kind == LineOpKind::Replace)
        .collect();
    replaces.sort_by_key(|op| op.start_line);
    for pair in replaces.windows(2) {
        let prev = pair[0];
        let curr = pair[1];
        if curr.start_line <= prev.end_line {
            return Err(FastToolsError::new(
                "invalid_input",
                format!(
                    "Overlapping line edits: [{}..{}] and [{}..{}].",
                    prev.start_line, prev.end_line, curr.start_line, curr.end_line
                ),
            ));
        }
    }
    for op in ops {
        if op.kind == LineOpKind::Replace {
            continue;
        }
        for rep in &replaces {
            if op.kind == LineOpKind::InsertAfter
                && op.start_line >= rep.start_line
                && op.start_line < rep.end_line
            {
                return Err(FastToolsError::new(
                    "invalid_input",
                    format!(
                        "Insert after line {} falls inside replaced range [{}..{}].",
                        op.start_line, rep.start_line, rep.end_line
                    ),
                ));
            }
            if op.kind == LineOpKind::InsertBefore
                && op.start_line > rep.start_line
                && op.start_line <= rep.end_line
            {
                return Err(FastToolsError::new(
                    "invalid_input",
                    format!(
                        "Insert before line {} falls inside replaced range [{}..{}].",
                        op.start_line, rep.start_line, rep.end_line
                    ),
                ));
            }
        }
    }
    Ok(())
}

pub fn execute_patch_lines(
    request: &FastToolsPatchLinesRequest,
) -> Result<FastToolsPatchLinesResponse, FastToolsError> {
    if request.edits.is_empty() || request.edits.len() > FAST_TOOLS_MAX_EDITS_PER_PATCH {
        return Err(FastToolsError::new(
            "invalid_input",
            format!("Edits must contain 1..={FAST_TOOLS_MAX_EDITS_PER_PATCH} entries."),
        ));
    }

    let writing = lock_workspace_writes();
    let loaded = read_workspace_text_file(&request.cwd, &request.path)?;
    let current_etag = compute_file_etag(&loaded.bytes);
    let split = split_file_text(&loaded.text);

    if let Some(expected_etag) = request.etag.as_deref() {
        if expected_etag != current_etag {
            let windows = request
                .edits
                .iter()
                .map(|edit| {
                    let anchor = edit
                        .start
                        .as_deref()
                        .or(edit.after.as_deref())
                        .or(edit.before.as_deref())
                        .or(edit.old.as_deref())
                        .unwrap_or("1#00");
                    let line = parse_anchor(anchor).map(|p| p.line).unwrap_or(1);
                    build_fresh_window(
                        &split.lines,
                        anchor,
                        line,
                        format!("File ETag changed (expected {expected_etag}, current {current_etag})."),
                    )
                })
                .collect();
            return Ok(FastToolsPatchLinesResponse::Stale {
                ok: false,
                stale: true,
                path: loaded.file.relative_path,
                current_etag,
                reason: format!("File \"{}\" changed on disk (ETag mismatch).", request.path),
                windows,
            });
        }
    }

    let mut ops = Vec::with_capacity(request.edits.len());
    let mut stale_windows = Vec::new();

    for (idx, edit) in request.edits.iter().enumerate() {
        let mode_count = usize::from(edit.start.is_some())
            + usize::from(edit.old.is_some())
            + usize::from(edit.after.is_some())
            + usize::from(edit.before.is_some());
        if mode_count != 1 {
            return Err(FastToolsError::new(
                "invalid_input",
                format!("Edit #{idx} must specify exactly one of start, old, after, or before."),
            ));
        }
        if let Some(ref start_anchor) = edit.start {
            let (start_line, start_win) = check_anchor(&split.lines, start_anchor, false)?;
            let end_anchor = edit.end.as_deref().unwrap_or(start_anchor.as_str());
            let (end_line, end_win) = check_anchor(&split.lines, end_anchor, false)?;
            let start_stale = start_win.is_some();
            if let Some(w) = start_win {
                stale_windows.push(w);
            }
            if let Some(w) = end_win {
                if end_anchor != start_anchor.as_str() {
                    stale_windows.push(w);
                }
            } else if !start_stale {
                if end_line < start_line {
                    return Err(FastToolsError::new(
                        "invalid_input",
                        format!("Edit #{idx} has end line {end_line} before start line {start_line}."),
                    ));
                }
                ops.push(NormalizedLineOp {
                    kind: LineOpKind::Replace,
                    start_line,
                    end_line,
                    new_lines: split_edit_replacement_lines(&edit.content, true),
                    order_index: idx,
                });
            }
        } else if let Some(ref old) = edit.old {
            match find_text(&split.lines, old, &edit.content) {
                Ok((start_line, end_line, new_lines)) => ops.push(NormalizedLineOp {
                    kind: LineOpKind::Replace,
                    start_line,
                    end_line,
                    new_lines,
                    order_index: idx,
                }),
                Err(window) => stale_windows.push(window),
            }
        } else if let Some(ref after_anchor) = edit.after {
            let (line, win) = check_anchor(&split.lines, after_anchor, true)?;
            if let Some(w) = win {
                stale_windows.push(w);
            } else {
                ops.push(NormalizedLineOp {
                    kind: LineOpKind::InsertAfter,
                    start_line: line,
                    end_line: line,
                    new_lines: split_edit_replacement_lines(&edit.content, false),
                    order_index: idx,
                });
            }
        } else if let Some(ref before_anchor) = edit.before {
            let (line, win) = check_anchor(&split.lines, before_anchor, false)?;
            if let Some(w) = win {
                stale_windows.push(w);
            } else {
                ops.push(NormalizedLineOp {
                    kind: LineOpKind::InsertBefore,
                    start_line: line,
                    end_line: line,
                    new_lines: split_edit_replacement_lines(&edit.content, false),
                    order_index: idx,
                });
            }
        }
    }

    if !stale_windows.is_empty() {
        return Ok(FastToolsPatchLinesResponse::Stale {
            ok: false,
            stale: true,
            path: loaded.file.relative_path,
            current_etag,
            reason: format!("{} anchor(s) did not match current file lines.", stale_windows.len()),
            windows: stale_windows,
        });
    }

    assert_non_overlapping(&ops)?;

    // Apply bottom-to-top so splicing never invalidates earlier indices.
    ops.sort_by(|a, b| {
        b.start_line
            .cmp(&a.start_line)
            .then_with(|| (b.kind as u8).cmp(&(a.kind as u8)))
            .then_with(|| b.order_index.cmp(&a.order_index))
    });

    let mut next_lines = split.lines.clone();
    let mut next_eols = split.line_eols.clone();
    // New lines end like the ones they replace, or like the line next to them.
    let (line_eols, eol) = (&split.line_eols, split.eol);
    let endings = |from: usize, count: usize, replaced: usize| {
        let ending = move |n: usize| {
            let at = from + n.min(replaced.saturating_sub(1));
            line_eols.get(at).copied().unwrap_or(eol)
        };
        (0..count).map(ending).collect::<Vec<_>>()
    };
    let mut lines_added = 0usize;
    let mut lines_removed = 0usize;

    for op in &ops {
        match op.kind {
            LineOpKind::Replace => {
                let start_idx = op.start_line - 1;
                let end_idx = op.end_line;
                let removed = end_idx - start_idx;
                lines_removed += removed;
                lines_added += op.new_lines.len();
                next_lines.splice(start_idx..end_idx, op.new_lines.iter().cloned());
                let eols = endings(start_idx, op.new_lines.len(), removed);
                next_eols.splice(start_idx..end_idx, eols);
            }
            LineOpKind::InsertAfter => {
                let insert_idx = op.start_line;
                lines_added += op.new_lines.len();
                next_lines.splice(insert_idx..insert_idx, op.new_lines.iter().cloned());
                let eols = endings(insert_idx.saturating_sub(1), op.new_lines.len(), 1);
                next_eols.splice(insert_idx..insert_idx, eols);
            }
            LineOpKind::InsertBefore => {
                let insert_idx = op.start_line - 1;
                lines_added += op.new_lines.len();
                next_lines.splice(insert_idx..insert_idx, op.new_lines.iter().cloned());
                let eols = endings(insert_idx, op.new_lines.len(), 1);
                next_eols.splice(insert_idx..insert_idx, eols);
            }
        }
    }

    let trailing_newline = if split.lines.is_empty() {
        !next_lines.is_empty()
    } else {
        split.trailing_newline
    };
    let next_text = join_file_text(&SplitFileText {
        bom: split.bom,
        eol: split.eol,
        line_eols: next_eols,
        trailing_newline,
        lines: next_lines,
    });
    let next_bytes = next_text.as_bytes();
    let new_etag = compute_file_etag(next_bytes);

    #[cfg(unix)]
    let mode = Some(loaded.file.mode);
    #[cfg(not(unix))]
    let mode = None;

    write_workspace_file_atomic(&loaded.file.absolute_path, next_bytes, mode)?;
    drop(writing);
    let syntax = check_syntax_text(&loaded.file.relative_path, &next_text);

    Ok(FastToolsPatchLinesResponse::Applied {
        ok: true,
        path: loaded.file.relative_path,
        hunks_applied: ops.len(),
        lines_added,
        lines_removed,
        previous_etag: current_etag,
        new_etag,
        syntax,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replace(text: &str, edits: &[(&str, &str)]) -> Result<String, String> {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("saint-patch-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.js"), text).unwrap();
        let edit = |(old, content): &(&str, &str)| FastToolsLineEditInput {
            start: None,
            end: None,
            old: Some(old.to_string()),
            after: None,
            before: None,
            content: content.to_string(),
        };
        let request = FastToolsPatchLinesRequest {
            cwd: dir.to_string_lossy().into_owned(),
            path: "a.js".into(),
            etag: None,
            edits: edits.iter().map(edit).collect(),
        };
        let answer = execute_patch_lines(&request);
        let after = std::fs::read_to_string(dir.join("a.js")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        match answer.map_err(|error| error.message)? {
            FastToolsPatchLinesResponse::Applied { .. } => Ok(after),
            FastToolsPatchLinesResponse::Stale { windows, .. } => {
                Err(format!("{} {:?}", windows[0].reason, windows[0].lines))
            }
        }
    }

    #[test]
    fn text_is_replaced_wherever_it_starts_and_ends() {
        let text = "const a = { x: 1, y: 2 };\nif (a) {\n  b();\n}\n";
        for (old, content, expected) in [
            ("x: 1", "x: 9", "const a = { x: 9, y: 2 };\nif (a) {\n  b();\n}\n"),
            ("if (a) {\n  b();\n}", "b();", "const a = { x: 1, y: 2 };\nb();\n"),
            ("  b();\n", "  c();\n  d();\n", "const a = { x: 1, y: 2 };\nif (a) {\n  c();\n  d();\n}\n"),
            ("  b();\n", "", "const a = { x: 1, y: 2 };\nif (a) {\n}\n"),
            ("y: 2 };\nif (a)", "y: 2 };\n\nif (!a)", "const a = { x: 1, y: 2 };\n\nif (!a) {\n  b();\n}\n"),
        ] {
            assert_eq!(replace(text, &[(old, content)]).as_deref(), Ok(expected), "{old:?}");
        }
        let both = replace(text, &[("x: 1", "x: 3"), ("  b();", "  c();")]);
        assert_eq!(both.as_deref(), Ok("const a = { x: 3, y: 2 };\nif (a) {\n  c();\n}\n"));
        assert_eq!(replace("é = 1;\r\nb\r\n", &[("= 1;\nb", "= 2;\nb")]).as_deref(), Ok("é = 2;\r\nb\r\n"));
    }

    #[test]
    fn text_that_is_missing_or_not_unique_changes_nothing_and_shows_the_lines() {
        let missing = replace("a\nfoo(1);\n", &[("  foo(1);\nbar();", "x")]).unwrap_err();
        assert!(missing.contains("not in the file") && missing.contains("foo(1);"), "{missing}");
        let twice = replace("a\nb\na\n", &[("a", "c")]).unwrap_err();
        assert!(twice.contains("occurs 2 times, at lines 1, 3"), "{twice}");
    }
}
