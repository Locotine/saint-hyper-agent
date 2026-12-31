// FILE: read.rs
// Purpose: Fast workspace file reader supporting hash-anchored lines, pure-Rust
//          structural outline (TS/TSX/JS/JSX/Rust/Python), named symbol slices,
//          and ETag `ifNoneMatch` short-circuiting.
// Layer: Native Fast Tools subsystem

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::OnceLock;

use super::hashline::{compute_file_etag, format_anchor, format_hash_line, split_file_text};
use super::paths::read_workspace_text_file;
use super::syntax::detect_language;
use super::{
    FastToolsError, FastToolsOutlineSymbol, FAST_TOOLS_DEFAULT_READ_LINES,
    FAST_TOOLS_MAX_READ_LINES, FAST_TOOLS_WHOLE_FILE_BYTES, FAST_TOOLS_WHOLE_FILE_LINES,
};

/// How many symbols after the part read are named.
const MAX_MORE_SYMBOLS: usize = 60;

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
        /// Others that the asked name fits as well.
        #[serde(rename = "otherSymbols", skip_serializing_if = "Vec::is_empty")]
        other_symbols: Vec<String>,
        /// The symbols after `end_line`, when the caller did not say where to stop.
        #[serde(rename = "moreSymbols", skip_serializing_if = "Vec::is_empty")]
        more_symbols: Vec<String>,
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

/// For each line whether it starts inside a string or template that an earlier line opened: what
/// looks like code there is text. All false when a quote never ends, since then nothing is known.
fn lines_in_text(lines: &[String], rust: bool) -> Vec<bool> {
    enum In {
        Code,
        Comment(usize),
        /// Up to this quote and so many `#`; `None` when backslashes escape.
        Text(u8, Option<usize>),
    }
    let mut state = In::Code;
    let mut flags = Vec::with_capacity(lines.len());
    // Open braces inside each `${` of a template around the place.
    let mut templates: Vec<usize> = Vec::new();
    for line in lines {
        flags.push(matches!(state, In::Text(..)));
        let bytes = line.as_bytes();
        let mut before = b' ';
        let mut i = 0;
        while i < bytes.len() {
            let (b, next) = (bytes[i], bytes.get(i + 1).copied().unwrap_or(0));
            match state {
                In::Comment(depth) => {
                    if b == b'*' && next == b'/' {
                        state = if depth > 1 {
                            In::Comment(depth - 1)
                        } else {
                            In::Code
                        };
                        i += 1;
                    } else if rust && b == b'/' && next == b'*' {
                        state = In::Comment(depth + 1);
                        i += 1;
                    }
                }
                In::Text(quote, hashes) => {
                    if hashes.is_none() && b == b'\\' {
                        i += 1;
                    } else if quote == b'`' && b == b'$' && next == b'{' {
                        templates.push(0);
                        state = In::Code;
                        before = b'{';
                        i += 1;
                    } else if b == quote {
                        let wanted = hashes.unwrap_or(0);
                        if bytes[i + 1..]
                            .iter()
                            .take_while(|b| **b == b'#')
                            .take(wanted)
                            .count()
                            == wanted
                        {
                            state = In::Code;
                            before = quote;
                            i += wanted;
                        }
                    }
                }
                In::Code => {
                    if b == b'/' && next == b'/' {
                        break;
                    }
                    if b == b'/' && next == b'*' {
                        state = In::Comment(1);
                        i += 2;
                        continue;
                    }
                    if b == b'"' || (!rust && (b == b'`' || b == b'\'')) {
                        let hashes = bytes[..i].iter().rev().take_while(|b| **b == b'#').count();
                        let start = i - hashes;
                        let word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
                        let prefix = bytes[..start].iter().rev().take_while(|b| word(b)).count();
                        let prefix = &bytes[start - prefix..start];
                        let raw = rust && matches!(prefix, b"r" | b"br" | b"cr");
                        state = In::Text(b, raw.then_some(hashes));
                    } else if rust && b == b'\'' {
                        // A character, or else a lifetime.
                        let rest = &line[i + 1..];
                        let mut chars = rest.chars();
                        let first = chars.next();
                        if first == Some('\\') {
                            i += rest[1..]
                                .char_indices()
                                .skip(1)
                                .find(|(_, c)| *c == '\'')
                                .map_or(0, |(at, _)| at + 2);
                        } else if chars.next() == Some('\'') {
                            i += first.map_or(0, char::len_utf8) + 1;
                        }
                    } else if !rust && b == b'/' && b"(,=:[!&|?{};+> \t".contains(&before) {
                        // A regular expression; one that does not end here was a division.
                        let (mut at, mut class) = (i + 1, false);
                        while at < bytes.len() && (class || bytes[at] != b'/') {
                            match bytes[at] {
                                b'\\' => at += 1,
                                b'[' => class = true,
                                b']' => class = false,
                                _ => {}
                            }
                            at += 1;
                        }
                        if at < bytes.len() {
                            i = at;
                        }
                    } else if b == b'{' {
                        if let Some(open) = templates.last_mut() {
                            *open += 1;
                        }
                    } else if b == b'}' {
                        match templates.last_mut() {
                            Some(0) => {
                                templates.pop();
                                state = In::Text(b'`', None);
                            }
                            Some(open) => *open -= 1,
                            None => {}
                        }
                    }
                    if !b.is_ascii_whitespace() {
                        before = b;
                    }
                }
            }
            i += 1;
        }
        // Only templates and Rust strings go on after the line; an apostrophe in JSX text does not.
        if !rust && matches!(state, In::Text(b'"' | b'\'', _)) && !line.ends_with('\\') {
            state = In::Code;
        }
    }
    if matches!(state, In::Text(..)) || !templates.is_empty() {
        flags.fill(false);
    }
    flags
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

/// The last line of a TypeScript or JavaScript item, found by its indentation: the first closed
/// brace may only end a destructured parameter.
fn find_ts_item_end_line(lines: &[String], start_idx: usize, in_text: &[bool]) -> usize {
    let opens = |line: &str| line.ends_with(['{', '(', '[', '<']);
    let head = lines[start_idx].trim_end();
    if head.ends_with([';', '}']) {
        return start_idx + 1;
    }
    let indent = indent_of(head);
    let mut open = opens(head);
    // The body of `const a = 1` never follows on a line of its own.
    let may_open_below = !head.contains('=') || head.ends_with("=>");
    let mut last = start_idx;
    for (idx, line) in lines.iter().enumerate().skip(start_idx + 1) {
        let trimmed = line.trim();
        if in_text[idx] {
            last = idx;
            continue;
        }
        let comment = ["//", "/*", "*"]
            .iter()
            .any(|mark| trimmed.starts_with(mark));
        if trimmed.is_empty() || comment {
            continue;
        }
        if indent_of(line) <= indent {
            let closes = trimmed.starts_with(['}', ')', ']', '>']);
            if closes && indent_of(line) == indent {
                // `}: Props) {` ends the parameters, not the item.
                if !opens(trimmed) {
                    return idx + 1;
                }
                open = true;
            } else if !open
                && may_open_below
                && indent_of(line) == indent
                && trimmed.starts_with('{')
            {
                if trimmed.ends_with('}') {
                    return idx + 1;
                }
                open = true;
            } else if closes || !open {
                break;
            }
        }
        last = idx;
    }
    last + 1
}

/// The names that `export { a, b as c }` lists, as the file itself calls them.
fn listed_exports(lines: &[String]) -> HashSet<&str> {
    let mut names = HashSet::new();
    let mut inside = false;
    for line in lines {
        let list = match line.strip_prefix("export {") {
            Some(rest) => {
                inside = true;
                rest
            }
            None => line.as_str(),
        };
        if !inside {
            continue;
        }
        let list = list.split("//").next().unwrap_or_default();
        inside = !list.contains('}');
        let list = list.split('}').next().unwrap_or_default();
        names.extend(list.split(',').filter_map(|name| {
            let name = name.trim();
            name.strip_prefix("type ").unwrap_or(name).split_whitespace().next()
        }));
    }
    names
}

fn extract_ts_js_outline(lines: &[String]) -> (Vec<String>, Vec<FastToolsOutlineSymbol>) {
    let re = ts_regexes();
    let in_text = lines_in_text(lines, false);
    let listed = listed_exports(lines);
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
                let end_line = find_ts_item_end_line(lines, idx, &in_text);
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
                let end_line = find_ts_item_end_line(lines, idx, &in_text);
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
                let end_line = find_ts_item_end_line(lines, idx, &in_text);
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
                let end_line = find_ts_item_end_line(lines, idx, &in_text);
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
                let end_line = find_ts_item_end_line(lines, idx, &in_text);
                symbols.push(FastToolsOutlineSymbol {
                    kind: "enum".to_string(),
                    name,
                    signature: summarize_signature(raw),
                    start_line,
                    end_line,
                    anchor: format_anchor(start_line, raw),
                });
            } else if let Some(caps) = re.var_decl.captures(trimmed) {
                let name = caps[2].to_string();
                let is_exported = caps.get(1).is_some() || listed.contains(name.as_str());
                let rest = &caps[3];
                let end_line = find_ts_item_end_line(lines, idx, &in_text);
                // The arrow may come after parameters on lines of their own.
                let is_fn = rest.contains("=>")
                    || rest.contains("function")
                    || lines[start_line..end_line]
                        .iter()
                        .any(|line| line.starts_with([')', '}']) && line.contains("=>"));
                if is_fn || is_exported {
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
                        let end_line = find_ts_item_end_line(lines, idx, &in_text);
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

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches([' ', '\t']).len()
}

/// The last line of a Rust item, found by its indentation: counting braces goes wrong at
/// lifetimes and raw strings.
fn find_rust_item_end_line(lines: &[String], start_idx: usize, in_text: &[bool]) -> usize {
    let ends = |line: &str| line.ends_with(';') || line.ends_with('}');
    if ends(lines[start_idx].trim_end()) {
        return start_idx + 1;
    }
    let indent = indent_of(&lines[start_idx]);
    for (idx, line) in lines.iter().enumerate().skip(start_idx + 1) {
        let trimmed = line.trim();
        if in_text[idx] || trimmed.is_empty() || indent_of(line) > indent {
            continue;
        }
        if indent_of(line) < indent {
            break;
        }
        // `) -> T {` and `where` still belong to the head.
        if trimmed.starts_with('}') || trimmed.ends_with(';') {
            return idx + 1;
        }
    }
    find_brace_block_end_line(lines, start_idx)
}

/// `Type`, or `Trait for Type`, and the type alone, of an `impl` line.
fn rust_impl_name(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix("unsafe ").unwrap_or(line);
    let mut rest = rest.strip_prefix("impl")?;
    if rest.starts_with('<') {
        let mut depth = 0usize;
        let mut previous = ' ';
        let end = rest.char_indices().find_map(|(at, c)| {
            match c {
                '<' => depth += 1,
                '>' if previous != '-' => depth -= 1,
                _ => {}
            }
            previous = c;
            (depth == 0).then_some(at + 1)
        })?;
        rest = &rest[end..];
    } else if !rest.starts_with(' ') {
        return None;
    }
    let simple = |path: &str| {
        let path = path.trim().trim_start_matches('&');
        let path = path.split('<').next().unwrap_or_default().trim();
        let name = path.rsplit([':', ' ']).next().unwrap_or_default();
        let name = name.trim_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
        (!name.is_empty()).then(|| name.to_string())
    };
    let head = rest.split('{').next().unwrap_or_default();
    match head.split_once(" for ") {
        Some((of, target)) => {
            let target = simple(target)?;
            Some((format!("{} for {target}", simple(of)?), target))
        }
        None => simple(head).map(|name| (name.clone(), name)),
    }
}

fn extract_rust_outline(lines: &[String]) -> (Vec<String>, Vec<FastToolsOutlineSymbol>) {
    static USE_RE: OnceLock<Regex> = OnceLock::new();
    static FN_RE: OnceLock<Regex> = OnceLock::new();
    static DECL_RE: OnceLock<Regex> = OnceLock::new();
    let use_re = USE_RE.get_or_init(|| Regex::new(r"^(?:pub(?:\([^)]*\))?\s+)?use\s+").unwrap());
    let fn_re = FN_RE.get_or_init(|| {
        Regex::new(
            r#"^(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(?:extern\s+(?:"[^"]*"\s+)?)?fn\s+([A-Za-z_][A-Za-z0-9_]*)"#,
        )
        .unwrap()
    });
    let decl_re = DECL_RE.get_or_init(|| {
        Regex::new(
            r"^(?:pub(?:\([^)]*\))?\s+)?(?:unsafe\s+)?(struct|enum|trait|type|const|static|mod)\s+(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)",
        )
        .unwrap()
    });

    let mut imports = Vec::new();
    let mut symbols = Vec::new();
    // The type or trait whose methods follow, its last line and how far they are indented.
    let mut container: Option<(String, usize, Option<usize>)> = None;
    let in_text = lines_in_text(lines, true);
    for (idx, raw) in lines.iter().enumerate() {
        if in_text[idx] {
            continue;
        }
        let trimmed = raw.trim();
        if use_re.is_match(trimmed) {
            if imports.len() < 80 {
                imports.push(trimmed.to_string());
            }
            continue;
        }
        let function = || Some(fn_re.captures(trimmed)?[1].to_string());
        let (kind, name) = if raw.starts_with(' ') || raw.starts_with('\t') {
            let Some((owner, last, body)) = container.as_mut().filter(|(_, last, _)| idx < *last)
            else {
                continue;
            };
            let _ = last;
            if trimmed.is_empty() || *body.get_or_insert(indent_of(raw)) != indent_of(raw) {
                continue;
            }
            match function() {
                Some(name) => ("method", format!("{owner}.{name}")),
                None => continue,
            }
        } else if let Some(name) = function() {
            ("function", name)
        } else if let Some((name, target)) = rust_impl_name(trimmed) {
            container = Some((target, find_rust_item_end_line(lines, idx, &in_text), None));
            ("impl", name)
        } else if let Some(caps) = decl_re.captures(trimmed) {
            let kind = caps.get(1).map_or("", |kind| kind.as_str());
            let name = caps[2].to_string();
            if kind == "trait" {
                container = Some((
                    name.clone(),
                    find_rust_item_end_line(lines, idx, &in_text),
                    None,
                ));
            }
            (kind, name)
        } else {
            continue;
        };
        let start_line = idx + 1;
        symbols.push(FastToolsOutlineSymbol {
            kind: kind.to_string(),
            name,
            signature: summarize_signature(raw),
            start_line,
            end_line: find_rust_item_end_line(lines, idx, &in_text),
            anchor: format_anchor(start_line, raw),
        });
    }
    (imports, symbols)
}

/// The symbols a name may mean, the likeliest first. A Rust type goes before its `impl` blocks,
/// which carry its name too.
fn symbols_named<'a>(
    symbols: &'a [FastToolsOutlineSymbol],
    name: &str,
) -> Vec<&'a FastToolsOutlineSymbol> {
    let mut found: Vec<_> = symbols.iter().filter(|s| s.name == name).collect();
    if found.iter().any(|s| s.kind != "impl") {
        found.retain(|s| s.kind != "impl");
    }
    if found.is_empty() {
        let suffix = format!(".{name}");
        found.extend(symbols.iter().filter(|s| s.name.ends_with(&suffix)));
    }
    found
}

/// `name 12-40`, as `mode: "symbol"` and a line range take it.
fn place(symbol: &FastToolsOutlineSymbol) -> String {
    format!("{} {}-{}", symbol.name, symbol.start_line, symbol.end_line)
}

/// The smallest symbol around each line, without repeats. One too long to read at once is
/// left out: it would not say which part matters.
pub(crate) fn enclosing_symbols(file_path: &str, text: &str, found: &[usize]) -> Vec<String> {
    let lines = split_file_text(text).lines;
    let (_, _, symbols) = extract_outline(file_path, text, &lines);
    let mut places: Vec<String> = Vec::new();
    for line in found {
        let around = symbols.iter().filter(|s| {
            (s.start_line..=s.end_line).contains(line)
                && s.end_line - s.start_line < FAST_TOOLS_WHOLE_FILE_LINES
        });
        let place = around.min_by_key(|s| s.end_line - s.start_line).map(place);
        if let Some(place) = place.filter(|place| !places.contains(place)) {
            places.push(place);
        }
    }
    places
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
            let same_name = symbols_named(&symbols, symbol_name);
            let target = same_name.first().map(|symbol| (*symbol).clone());
            let other_symbols = same_name
                .iter()
                .skip(1)
                .map(|symbol| place(symbol))
                .collect();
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
                other_symbols,
                more_symbols: Vec::new(),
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
                    other_symbols: Vec::new(),
                    more_symbols: Vec::new(),
                });
            }
            let start_line = request.start.unwrap_or(1).max(1).min(total_lines);
            let requested_end = match request.end {
                Some(e) => e.max(start_line).min(total_lines),
                None if total_lines < FAST_TOOLS_WHOLE_FILE_LINES
                    && loaded.bytes.len() <= FAST_TOOLS_WHOLE_FILE_BYTES =>
                {
                    total_lines
                }
                None => (start_line + FAST_TOOLS_DEFAULT_READ_LINES - 1).min(total_lines),
            };
            let capped_end = requested_end.min(start_line + FAST_TOOLS_MAX_READ_LINES - 1);
            let mut out_lines = Vec::with_capacity(capped_end - start_line + 1);
            for line_num in start_line..=capped_end {
                out_lines.push(format_hash_line(line_num, &split.lines[line_num - 1]));
            }
            let more_symbols = if request.end.is_none() && capped_end < total_lines {
                let (_, _, symbols) =
                    extract_outline(&loaded.file.relative_path, &loaded.text, &split.lines);
                let after = symbols.iter().filter(|s| s.end_line > capped_end);
                after.take(MAX_MORE_SYMBOLS).map(place).collect()
            } else {
                Vec::new()
            };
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
                other_symbols: Vec::new(),
                more_symbols,
            })
        }
        other => Err(FastToolsError::new(
            "invalid_input",
            format!("Unsupported read mode \"{other}\". Expected lines, outline, or symbol."),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_constant_that_the_export_list_names_is_a_symbol() {
        let text = "const own = 1;\nconst Dialog = Primitive.Root;\nconst manager = make();\n\
                    export { Dialog, type Props };\nexport {\n  manager as toastManager, // shared\n};\n";
        let lines = split_file_text(text).lines;
        let (_, _, symbols) = extract_outline("a.tsx", text, &lines);
        let names: Vec<&str> = symbols.iter().map(|symbol| symbol.name.as_str()).collect();
        assert_eq!(names, ["Dialog", "manager"]);
    }

    fn outline(path: &str, text: &str) -> Vec<String> {
        let lines = split_file_text(text).lines;
        let (_, _, symbols) = extract_outline(path, text, &lines);
        symbols.iter().map(place).collect()
    }

    #[test]
    fn rust_symbols_include_methods_and_end_where_they_end() {
        let text = r##"use a::b;
pub(crate) const fn one<'a>(x: &'a str) -> &'a str {
    x
}
const JSON: &str = r#"{"open": "{"#;
struct Plain;
impl<'a, T: Into<Vec<T>>> Holder<'a, T> {
    /// Text { here.
    pub async fn get(
        &self,
    ) -> char {
        '{'
    }

    fn set(&mut self) {}
}
impl std::fmt::Display for Holder<'_, u8> {
    fn fmt(&self) -> Result {
        fn inner() {}
    }
}
trait Named {
    fn name(&self) -> String;
}
fn last()
where
    u8: Copy,
{
}
"##;
        let expected = [
            "one 2-4",
            "JSON 5-5",
            "Plain 6-6",
            "Holder 7-16",
            "Holder.get 9-13",
            "Holder.set 15-15",
            "Display for Holder 17-21",
            "Holder.fmt 18-20",
            "Named 22-24",
            "Named.name 23-23",
            "last 25-29",
        ];
        assert_eq!(outline("a.rs", text), expected);
        let found = enclosing_symbols("a.rs", text, &[1, 3, 10, 12, 19]);
        assert_eq!(found, ["one 2-4", "Holder.get 9-13", "Holder.fmt 18-20"]);
        assert!(enclosing_symbols("a.txt", text, &[3]).is_empty());
    }

    #[test]
    fn text_that_looks_like_code_does_not_end_a_symbol() {
        let rust = r##"fn sql() -> &'static str {
    let quote = '"';
    let _: char = '\'';
    "SELECT 1
;
fn hidden() {}
"
}
fn raw<'a>(x: &'a str) {
    r#"
}
"#;
}
fn last() {}
"##;
        assert_eq!(outline("a.rs", rust), ["sql 1-8", "raw 9-13", "last 14-14"]);
        let script = r##"function below()
{
  return 1;
}
class Braces
  extends Base
{
  a = 1;
}
export function page() {
  const quote = /[`'"/]/g;
  // don't
  return `
${[1].map((x) => { return `${x}`; })}
}
`;
}
export const text = `
one
`;
const one = 1
{
}
function last() {}
"##;
        let expected = [
            "below 1-4",
            "Braces 5-9",
            "page 10-17",
            "text 18-20",
            "last 24-24",
        ];
        assert_eq!(outline("a.ts", script), expected);
        // A quote that never ends proves nothing.
        assert_eq!(
            outline("a.ts", "function a() {\n  `\n}\nfunction b() {}\n"),
            ["a 1-3", "b 4-4"]
        );
    }

    #[test]
    fn a_name_that_several_symbols_have_is_told_apart() {
        let text = "struct A;\nimpl A {\n    fn new() {}\n}\nimpl B {\n    fn new() {}\n}\n";
        let lines = split_file_text(text).lines;
        let (_, _, symbols) = extract_outline("a.rs", text, &lines);
        let named = |name: &str| {
            symbols_named(&symbols, name)
                .into_iter()
                .map(place)
                .collect::<Vec<_>>()
        };
        assert_eq!(named("A"), ["A 1-1"]);
        assert_eq!(named("A.new"), ["A.new 3-3"]);
        assert_eq!(named("new"), ["A.new 3-3", "B.new 6-6"]);
    }

    #[test]
    fn typescript_symbols_end_after_their_body() {
        let text = r##"export function Row({
  a,
}: {
  a: string;
}) {
  return `
text
`;
}
export type Kind =
  | "a"
  | "b";

/**
 * About the next one.
 */
export const NAME = "x"
type Part = Pick<
  Box,
  "get"
> & {
  a: string;
};
const pick = (input: {
  a: string;
}): string => {
  return input.a;
};
export class Box {
  get(
    key: string,
  ): string {
    return key;
  }
}
"##;
        let expected = [
            "Row 1-9",
            "Kind 10-12",
            "NAME 17-17",
            "Part 18-23",
            "pick 24-28",
            "Box 29-35",
            "Box.get 30-34",
        ];
        assert_eq!(outline("a.tsx", text), expected);
    }

    #[test]
    fn a_file_under_the_limit_is_read_whole_and_a_longer_one_in_parts() {
        let dir = std::env::temp_dir().join(format!("saint-read-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let read = |lines: usize, width: usize, start: Option<usize>, end: Option<usize>| {
            let mut text = format!("// {}\n", "x".repeat(width)).repeat(lines - 3);
            text.push_str("fn last() {\n    1;\n}");
            std::fs::write(dir.join("a.rs"), text).unwrap();
            let request = FastToolsReadRequest {
                cwd: dir.to_string_lossy().into_owned(),
                path: "a.rs".into(),
                mode: "lines".into(),
                start,
                end,
                symbol: None,
                if_none_match: None,
            };
            match execute_read(&request).unwrap() {
                FastToolsReadResponse::Lines {
                    start_line,
                    end_line,
                    truncated,
                    more_symbols,
                    ..
                } => (start_line, end_line, truncated, more_symbols),
                other => panic!("{other:?}"),
            }
        };
        let part = |place: &str| (1, 200, true, vec![place.to_string()]);
        assert_eq!(read(399, 1, None, None), (1, 399, false, vec![]));
        assert_eq!(read(399, 1, Some(50), None), (50, 399, false, vec![]));
        assert_eq!(read(400, 1, None, None), part("last 398-400"));
        assert_eq!(read(400, 1, Some(201), None), (201, 400, false, vec![]));
        assert_eq!(read(400, 1, None, Some(300)), (1, 300, true, vec![]));
        // Few but very long lines.
        assert_eq!(read(399, 300, None, None), part("last 397-399"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
