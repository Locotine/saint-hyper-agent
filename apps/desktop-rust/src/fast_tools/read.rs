// FILE: read.rs
// Purpose: Fast workspace file reader supporting hash-anchored lines, pure-Rust
//          structural outline (TS/TSX/JS/JSX/Rust/Python), named symbol slices,
//          and ETag `ifNoneMatch` short-circuiting.
// Layer: Native Fast Tools subsystem

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

use super::hashline::{compute_file_etag, format_anchor, format_hash_line, split_file_text};
use super::paths::read_workspace_text_file;
use super::syntax::detect_language;
use super::{
    FastToolsError, FastToolsOutlineSymbol, FAST_TOOLS_DEFAULT_READ_LINES,
    FAST_TOOLS_MAX_READ_LINES,
};

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FastToolsReadRequest {
    pub cwd: String,
    pub path: String,
    pub mode: String,
    pub start: Option<usize>,
    pub end: Option<usize>,
    pub symbol: Option<String>,
    pub if_none_match: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum FastToolsReadResponse {
    Unchanged {
        unchanged: bool,
        path: String,
        etag: String,
        #[serde(rename = "totalLines")]
        total_lines: usize,
    },
    Lines {
        unchanged: bool,
        mode: String,
        path: String,
        etag: String,
        #[serde(rename = "totalLines")]
        total_lines: usize,
        #[serde(rename = "startLine")]
        start_line: usize,
        #[serde(rename = "endLine")]
        end_line: usize,
        truncated: bool,
        lines: Vec<String>,
        #[serde(rename = "matchedSymbol", skip_serializing_if = "Option::is_none")]
        matched_symbol: Option<FastToolsOutlineSymbol>,
    },
    Outline {
        unchanged: bool,
        mode: String,
        path: String,
        etag: String,
        #[serde(rename = "totalLines")]
        total_lines: usize,
        language: Option<String>,
        imports: Vec<String>,
        symbols: Vec<FastToolsOutlineSymbol>,
    },
}

fn summarize_signature(line_text: &str) -> String {
    let trimmed = line_text.trim();
    let cut = match trimmed.find('{') {
        Some(idx) => trimmed[..idx].trim(),
        None => trimmed,
    };
    let base = if cut.is_empty() { trimmed } else { cut };
    if base.chars().count() > 160 {
        let mut s: String = base.chars().take(157).collect();
        s.push_str("...");
        s
    } else {
        base.to_string()
    }
}

/// Count brace delta `{` - `}` on one line while skipping string literals & line comments.
fn line_brace_delta(line: &str) -> (i32, bool) {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut delta = 0i32;
    let mut saw_open = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            break;
        }
        if b == b'"' || b == b'\'' || b == b'`' {
            let quote = b;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                } else if bytes[i] == quote {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if b == b'{' {
            delta += 1;
            saw_open = true;
        } else if b == b'}' {
            delta -= 1;
        }
        i += 1;
    }
    (delta, saw_open)
}

fn find_brace_block_end_line(lines: &[String], start_idx: usize) -> usize {
    let mut depth = 0i32;
    let mut seen_open = false;
    for (offset, line) in lines[start_idx..].iter().enumerate() {
        let (delta, opened) = line_brace_delta(line);
        if opened {
            seen_open = true;
        }
        depth += delta;
        if seen_open && depth <= 0 {
            return start_idx + offset + 1;
        }
        if !seen_open && line.trim_end().ends_with(';') {
            return start_idx + offset + 1;
        }
    }
    (start_idx + 1).min(lines.len())
}

struct TsOutlineRegexes {
    func: Regex,
    class: Regex,
    iface: Regex,
    type_alias: Regex,
    enum_decl: Regex,
    var_decl: Regex,
    method: Regex,
}

fn ts_regexes() -> &'static TsOutlineRegexes {
    static RE: OnceLock<TsOutlineRegexes> = OnceLock::new();
    RE.get_or_init(|| TsOutlineRegexes {
        func: Regex::new(
            r"^(?:export\s+)?(?:default\s+)?(?:declare\s+)?(?:async\s+)?function\*?\s+([A-Za-z_$][A-Za-z0-9_$]*)",
        )
        .unwrap(),
        class: Regex::new(
            r"^(?:export\s+)?(?:default\s+)?(?:declare\s+)?(?:abstract\s+)?class\s+([A-Za-z_$][A-Za-z0-9_$]*)",
        )
        .unwrap(),
        iface: Regex::new(
            r"^(?:export\s+)?(?:declare\s+)?interface\s+([A-Za-z_$][A-Za-z0-9_$]*)",
        )
        .unwrap(),
        type_alias: Regex::new(
            r"^(?:export\s+)?(?:declare\s+)?type\s+([A-Za-z_$][A-Za-z0-9_$]*)",
        )
        .unwrap(),
        enum_decl: Regex::new(
            r"^(?:export\s+)?(?:declare\s+)?(?:const\s+)?enum\s+([A-Za-z_$][A-Za-z0-9_$]*)",
        )
        .unwrap(),
        var_decl: Regex::new(
            r"^(export\s+)?(?:declare\s+)?(?:const|let|var)\s+([A-Za-z_$][A-Za-z0-9_$]*)\b(.*)$",
        )
        .unwrap(),
        method: Regex::new(
            r"^(?:(?:public|private|protected|static|readonly|override|abstract|async|get|set)\s+)*([A-Za-z_$][A-Za-z0-9_$]*)\s*(?:<[^>]*>)?\s*\(",
        )
        .unwrap(),
    })
}

fn extract_ts_js_outline(lines: &[String]) -> (Vec<String>, Vec<FastToolsOutlineSymbol>) {
    let re = ts_regexes();
    let mut imports = Vec::new();
    let mut symbols = Vec::new();

    let mut depth = 0i32;
    let mut in_block_comment = false;
    let mut active_class: Option<(String, i32)> = None;

    for (idx, raw) in lines.iter().enumerate() {
        let trimmed = raw.trim();
        let start_line = idx + 1;

        if in_block_comment {
            if trimmed.contains("*/") {
                in_block_comment = false;
            }
            continue;
        }
        if trimmed.starts_with("/*") {
            if !trimmed.contains("*/") {
                in_block_comment = true;
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('*') {
            continue;
        }

        if depth == 0 {
            if trimmed.starts_with("import ") || trimmed.starts_with("import{") {
                if imports.len() < 80 {
                    imports.push(trimmed.to_string());
                }
            } else if let Some(caps) = re.func.captures(trimmed) {
                let name = caps[1].to_string();
                let end_line = find_brace_block_end_line(lines, idx);
                symbols.push(FastToolsOutlineSymbol {
                    kind: "function".to_string(),
                    name,
                    signature: summarize_signature(raw),
                    start_line,
                    end_line,
                    anchor: format_anchor(start_line, raw),
                });
            } else if let Some(caps) = re.class.captures(trimmed) {
                let class_name = caps[1].to_string();
                let end_line = find_brace_block_end_line(lines, idx);
                symbols.push(FastToolsOutlineSymbol {
                    kind: "class".to_string(),
                    name: class_name.clone(),
                    signature: summarize_signature(raw),
                    start_line,
                    end_line,
                    anchor: format_anchor(start_line, raw),
                });
                active_class = Some((class_name, 1));
            } else if let Some(caps) = re.iface.captures(trimmed) {
                let name = caps[1].to_string();
                let end_line = find_brace_block_end_line(lines, idx);
                symbols.push(FastToolsOutlineSymbol {
                    kind: "interface".to_string(),
                    name,
                    signature: summarize_signature(raw),
                    start_line,
                    end_line,
                    anchor: format_anchor(start_line, raw),
                });
            } else if let Some(caps) = re.type_alias.captures(trimmed) {
                let name = caps[1].to_string();
                let end_line = find_brace_block_end_line(lines, idx);
                symbols.push(FastToolsOutlineSymbol {
                    kind: "type".to_string(),
                    name,
                    signature: summarize_signature(raw),
                    start_line,
                    end_line,
                    anchor: format_anchor(start_line, raw),
                });
            } else if let Some(caps) = re.enum_decl.captures(trimmed) {
                let name = caps[1].to_string();
                let end_line = find_brace_block_end_line(lines, idx);
                symbols.push(FastToolsOutlineSymbol {
                    kind: "enum".to_string(),
                    name,
                    signature: summarize_signature(raw),
                    start_line,
                    end_line,
                    anchor: format_anchor(start_line, raw),
                });
            } else if let Some(caps) = re.var_decl.captures(trimmed) {
                let is_exported = caps.get(1).is_some();
                let name = caps[2].to_string();
                let rest = &caps[3];
                let is_fn = rest.contains("=>") || rest.contains("function");
                if is_fn || is_exported {
                    let end_line = find_brace_block_end_line(lines, idx);
                    symbols.push(FastToolsOutlineSymbol {
                        kind: if is_fn { "function" } else { "const" }.to_string(),
                        name,
                        signature: summarize_signature(raw),
                        start_line,
                        end_line,
                        anchor: format_anchor(start_line, raw),
                    });
                }
            }
        } else if let Some((ref class_name, class_depth)) = active_class {
            if depth == class_depth {
                if let Some(caps) = re.method.captures(trimmed) {
                    let mname = &caps[1];
                    if !matches!(
                        mname,
                        "constructor" | "if" | "for" | "while" | "switch" | "catch" | "return"
                    ) {
                        let end_line = find_brace_block_end_line(lines, idx);
                        symbols.push(FastToolsOutlineSymbol {
                            kind: "method".to_string(),
                            name: format!("{class_name}.{mname}"),
                            signature: summarize_signature(raw),
                            start_line,
                            end_line,
                            anchor: format_anchor(start_line, raw),
                        });
                    }
                }
            }
        }

        let (delta, _) = line_brace_delta(raw);
        depth = (depth + delta).max(0);
        if depth == 0 {
            active_class = None;
        }
    }

    (imports, symbols)
}

fn extract_rust_outline(lines: &[String]) -> (Vec<String>, Vec<FastToolsOutlineSymbol>) {
    static USE_RE: OnceLock<Regex> = OnceLock::new();
    static DECL_RE: OnceLock<Regex> = OnceLock::new();
    let use_re = USE_RE.get_or_init(|| Regex::new(r"^(?:pub(?:\([^)]*\))?\s+)?use\s+").unwrap());
    let decl_re = DECL_RE.get_or_init(|| {
        Regex::new(
            r"^(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(fn|struct|enum|trait|type|const|mod|impl)\s+([A-Za-z_][A-Za-z0-9_]*)",
        )
        .unwrap()
    });

    let mut imports = Vec::new();
    let mut symbols = Vec::new();
    for (idx, raw) in lines.iter().enumerate() {
        let trimmed = raw.trim();
        if use_re.is_match(trimmed) {
            if imports.len() < 80 {
                imports.push(trimmed.to_string());
            }
            continue;
        }
        if raw.starts_with(' ') || raw.starts_with('\t') {
            continue;
        }
        if let Some(caps) = decl_re.captures(trimmed) {
            let raw_kind = &caps[1];
            let name = caps[2].to_string();
            let kind = if raw_kind == "fn" { "function" } else { raw_kind };
            let start_line = idx + 1;
            let end_line = find_brace_block_end_line(lines, idx);
            symbols.push(FastToolsOutlineSymbol {
                kind: kind.to_string(),
                name,
                signature: summarize_signature(raw),
                start_line,
                end_line,
                anchor: format_anchor(start_line, raw),
            });
        }
    }
    (imports, symbols)
}

fn extract_python_outline(lines: &[String]) -> (Vec<String>, Vec<FastToolsOutlineSymbol>) {
    static DECL_RE: OnceLock<Regex> = OnceLock::new();
    let decl_re = DECL_RE.get_or_init(|| {
        Regex::new(r"^([ \t]*)(?:async\s+)?(def|class)\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap()
    });

    let mut imports = Vec::new();
    let mut symbols = Vec::new();
    for (idx, raw) in lines.iter().enumerate() {
        let trimmed = raw.trim();
        if !raw.starts_with(' ')
            && !raw.starts_with('\t')
            && (trimmed.starts_with("import ") || trimmed.starts_with("from "))
        {
            if imports.len() < 80 {
                imports.push(trimmed.to_string());
            }
            continue;
        }
        if let Some(caps) = decl_re.captures(raw) {
            let indent = caps[1].len();
            let raw_kind = &caps[2];
            let name = caps[3].to_string();
            let kind = if raw_kind == "class" {
                "class"
            } else if indent > 0 {
                "method"
            } else {
                "function"
            };
            let mut end_line = idx + 1;
            for (j, next) in lines.iter().enumerate().skip(idx + 1) {
                if next.trim().is_empty() {
                    continue;
                }
                let next_indent = next.len() - next.trim_start_matches([' ', '\t']).len();
                if next_indent <= indent {
                    break;
                }
                end_line = j + 1;
            }
            symbols.push(FastToolsOutlineSymbol {
                kind: kind.to_string(),
                name,
                signature: summarize_signature(raw),
                start_line: idx + 1,
                end_line,
                anchor: format_anchor(idx + 1, raw),
            });
        }
    }
    (imports, symbols)
}

pub fn extract_outline(
    file_path: &str,
    _text: &str,
    lines: &[String],
) -> (Option<String>, Vec<String>, Vec<FastToolsOutlineSymbol>) {
    let Some(lang) = detect_language(file_path) else {
        return (None, Vec::new(), Vec::new());
    };
    let (imports, symbols) = match lang {
        "typescript" | "tsx" | "javascript" | "jsx" => extract_ts_js_outline(lines),
        "rust" => extract_rust_outline(lines),
        "python" => extract_python_outline(lines),
        _ => (Vec::new(), Vec::new()),
    };
    (Some(lang.to_string()), imports, symbols)
}

pub fn execute_read(request: &FastToolsReadRequest) -> Result<FastToolsReadResponse, FastToolsError> {
    let loaded = read_workspace_text_file(&request.cwd, &request.path)?;
    let etag = compute_file_etag(&loaded.bytes);
    let split = split_file_text(&loaded.text);
    let total_lines = split.lines.len();

    if request.if_none_match.as_deref() == Some(etag.as_str()) {
        return Ok(FastToolsReadResponse::Unchanged {
            unchanged: true,
            path: loaded.file.relative_path,
            etag,
            total_lines,
        });
    }

    match request.mode.as_str() {
        "outline" => {
            let (language, imports, symbols) =
                extract_outline(&loaded.file.relative_path, &loaded.text, &split.lines);
            Ok(FastToolsReadResponse::Outline {
                unchanged: false,
                mode: "outline".to_string(),
                path: loaded.file.relative_path,
                etag,
                total_lines,
                language,
                imports,
                symbols,
            })
        }
        "symbol" => {
            let symbol_name = request
                .symbol
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    FastToolsError::new(
                        "invalid_input",
                        "mode \"symbol\" requires a \"symbol\" name.",
                    )
                })?;
            let (_, _, symbols) =
                extract_outline(&loaded.file.relative_path, &loaded.text, &split.lines);
            let target = symbols
                .iter()
                .find(|s| s.name == symbol_name)
                .or_else(|| {
                    let suffix = format!(".{symbol_name}");
                    symbols.iter().find(|s| s.name.ends_with(&suffix))
                })
                .cloned();
            let Some(target) = target else {
                let available: Vec<&str> = symbols.iter().take(20).map(|s| s.name.as_str()).collect();
                let hint = if available.is_empty() {
                    String::new()
                } else {
                    format!(" Available: {}", available.join(", "))
                };
                return Err(FastToolsError::new(
                    "symbol_not_found",
                    format!(
                        "Symbol \"{symbol_name}\" not found in \"{}\".{hint}",
                        loaded.file.relative_path
                    ),
                ));
            };
            let capped_end = target
                .end_line
                .min(target.start_line + FAST_TOOLS_MAX_READ_LINES - 1)
                .min(total_lines);
            let mut out_lines = Vec::with_capacity(capped_end.saturating_sub(target.start_line) + 1);
            for line_num in target.start_line..=capped_end {
                out_lines.push(format_hash_line(line_num, &split.lines[line_num - 1]));
            }
            Ok(FastToolsReadResponse::Lines {
                unchanged: false,
                mode: "symbol".to_string(),
                path: loaded.file.relative_path,
                etag,
                total_lines,
                start_line: target.start_line,
                end_line: capped_end,
                truncated: capped_end < target.end_line,
                lines: out_lines,
                matched_symbol: Some(target),
            })
        }
        "lines" => {
            if total_lines == 0 {
                return Ok(FastToolsReadResponse::Lines {
                    unchanged: false,
                    mode: "lines".to_string(),
                    path: loaded.file.relative_path,
                    etag,
                    total_lines: 0,
                    start_line: 0,
                    end_line: 0,
                    truncated: false,
                    lines: Vec::new(),
                    matched_symbol: None,
                });
            }
            let start_line = request.start.unwrap_or(1).max(1).min(total_lines);
            let requested_end = match request.end {
                Some(e) => e.max(start_line).min(total_lines),
                None => (start_line + FAST_TOOLS_DEFAULT_READ_LINES - 1).min(total_lines),
            };
            let capped_end = requested_end.min(start_line + FAST_TOOLS_MAX_READ_LINES - 1);
            let mut out_lines = Vec::with_capacity(capped_end - start_line + 1);
            for line_num in start_line..=capped_end {
                out_lines.push(format_hash_line(line_num, &split.lines[line_num - 1]));
            }
            Ok(FastToolsReadResponse::Lines {
                unchanged: false,
                mode: "lines".to_string(),
                path: loaded.file.relative_path,
                etag,
                total_lines,
                start_line,
                end_line: capped_end,
                truncated: capped_end < total_lines,
                lines: out_lines,
                matched_symbol: None,
            })
        }
        other => Err(FastToolsError::new(
            "invalid_input",
            format!("Unsupported read mode \"{other}\". Expected lines, outline, or symbol."),
        )),
    }
}
