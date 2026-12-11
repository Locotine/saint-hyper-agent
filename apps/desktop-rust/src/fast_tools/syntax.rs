// FILE: syntax.rs
// Purpose: Pure-Rust sub-millisecond syntax checker for JSON/JSONC (`jsonc-parser`),
//          TOML (`toml_edit`), and comment/string-aware balanced delimiter & literal
//          checking for TypeScript, TSX, JavaScript, JSX, Rust, and Python.
//          Keeps the desktop binary lean (zero C tree-sitter grammar tables).
// Layer: Native Fast Tools subsystem

use std::path::Path;

use super::{FastToolsSyntaxError, FastToolsSyntaxResult};

pub fn detect_language(file_path: &str) -> Option<&'static str> {
    let ext = Path::new(file_path)
        .extension()
        .and_then(|s| s.to_str())?
        .to_ascii_lowercase();
    match ext.as_str() {
        "ts" | "mts" | "cts" => Some("typescript"),
        "tsx" => Some("tsx"),
        "js" | "mjs" | "cjs" => Some("javascript"),
        "jsx" => Some("jsx"),
        "rs" => Some("rust"),
        "py" => Some("python"),
        "json" => Some("json"),
        "jsonc" => Some("jsonc"),
        "toml" => Some("toml"),
        _ => None,
    }
}

fn check_balanced_delimiters(text: &str, lang: &str) -> Vec<FastToolsSyntaxError> {
    let is_python = lang == "python";
    let is_rust = lang == "rust";
    let is_js_like = matches!(lang, "typescript" | "tsx" | "javascript" | "jsx");

    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut col = 1usize;
    let mut stack: Vec<(u8, usize, usize)> = Vec::new();
    let mut errors: Vec<FastToolsSyntaxError> = Vec::new();

    while i < bytes.len() && errors.len() < 20 {
        let b = bytes[i];

        if b == b'\n' {
            line += 1;
            col = 1;
            i += 1;
            continue;
        }

        // Line comments
        if is_python && b == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
                col += 1;
            }
            continue;
        }
        if !is_python && b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
                col += 1;
            }
            continue;
        }

        // Block comments (/* ... */)
        if !is_python && b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            let start_line = line;
            let start_col = col;
            i += 2;
            col += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'\n' {
                    line += 1;
                    col = 1;
                    i += 1;
                } else if is_rust
                    && bytes[i] == b'/'
                    && i + 1 < bytes.len()
                    && bytes[i + 1] == b'*'
                {
                    depth += 1;
                    i += 2;
                    col += 2;
                } else if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                    col += 2;
                } else {
                    i += 1;
                    col += 1;
                }
            }
            if depth > 0 {
                errors.push(FastToolsSyntaxError {
                    line: start_line,
                    column: start_col,
                    end_line: line,
                    end_column: col,
                    message: "Unterminated block comment".to_string(),
                });
            }
            continue;
        }

        // Python triple-quoted strings
        if is_python
            && (b == b'"' || b == b'\'')
            && i + 2 < bytes.len()
            && bytes[i + 1] == b
            && bytes[i + 2] == b
        {
            let quote = b;
            let start_line = line;
            let start_col = col;
            i += 3;
            col += 3;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    if bytes[i + 1] == b'\n' {
                        line += 1;
                        col = 1;
                    } else {
                        col += 2;
                    }
                    i += 2;
                } else if bytes[i] == quote
                    && i + 2 < bytes.len()
                    && bytes[i + 1] == quote
                    && bytes[i + 2] == quote
                {
                    i += 3;
                    col += 3;
                    closed = true;
                    break;
                } else if bytes[i] == b'\n' {
                    line += 1;
                    col = 1;
                    i += 1;
                } else {
                    i += 1;
                    col += 1;
                }
            }
            if !closed {
                errors.push(FastToolsSyntaxError {
                    line: start_line,
                    column: start_col,
                    end_line: line,
                    end_column: col,
                    message: "Unterminated triple-quoted string".to_string(),
                });
            }
            continue;
        }

        // Rust raw string r#"..."# (skip body without interpreting escapes)
        if is_rust && b == b'r' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] == b'#' {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'"' {
                let hashes = j - (i + 1);
                let start_line = line;
                let start_col = col;
                col += (j + 1) - i;
                i = j + 1;
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == b'\n' {
                        line += 1;
                        col = 1;
                        i += 1;
                    } else if bytes[i] == b'"' {
                        let mut k = 0;
                        while k < hashes && i + 1 + k < bytes.len() && bytes[i + 1 + k] == b'#' {
                            k += 1;
                        }
                        if k == hashes {
                            i += 1 + hashes;
                            col += 1 + hashes;
                            closed = true;
                            break;
                        }
                        i += 1;
                        col += 1;
                    } else {
                        i += 1;
                        col += 1;
                    }
                }
                if !closed {
                    errors.push(FastToolsSyntaxError {
                        line: start_line,
                        column: start_col,
                        end_line: line,
                        end_column: col,
                        message: "Unterminated raw string literal".to_string(),
                    });
                }
                continue;
            }
        }

        // Rust lifetime or char literal vs JS/Python single-quoted string
        if is_rust && b == b'\'' {
            // Look ahead: char literal `'a'`, `'\n'`, `'\x7f'`, `'\u{1234}'` vs lifetime `'a`
            if i + 2 < bytes.len() && bytes[i + 1] == b'\\' {
                let mut j = i + 2;
                while j < bytes.len() && j < i + 12 && bytes[j] != b'\'' && bytes[j] != b'\n' {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'\'' {
                    col += (j + 1) - i;
                    i = j + 1;
                    continue;
                }
            } else if i + 2 < bytes.len() && bytes[i + 2] == b'\'' {
                col += 3;
                i += 3;
                continue;
            }
            // Otherwise it is a Rust lifetime token (e.g. `'a`, `'static`).
            i += 1;
            col += 1;
            continue;
        }

        // Standard quoted strings ("...", '...', and JS template literals `...`)
        if b == b'"' || (!is_rust && b == b'\'') || (is_js_like && b == b'`') {
            let quote = b;
            let multiline = quote == b'`' || is_rust;
            let start_line = line;
            let start_col = col;
            i += 1;
            col += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    if bytes[i + 1] == b'\n' {
                        line += 1;
                        col = 1;
                    } else {
                        col += 2;
                    }
                    i += 2;
                } else if bytes[i] == quote {
                    i += 1;
                    col += 1;
                    closed = true;
                    break;
                } else if bytes[i] == b'\n' {
                    if !multiline {
                        break;
                    }
                    line += 1;
                    col = 1;
                    i += 1;
                } else {
                    i += 1;
                    col += 1;
                }
            }
            if !closed {
                errors.push(FastToolsSyntaxError {
                    line: start_line,
                    column: start_col,
                    end_line: line,
                    end_column: col,
                    message: "Unterminated string literal".to_string(),
                });
            }
            continue;
        }

        match b {
            b'(' | b'[' | b'{' => stack.push((b, line, col)),
            b')' | b']' | b'}' => {
                let expected_open = match b {
                    b')' => b'(',
                    b']' => b'[',
                    _ => b'{',
                };
                match stack.last().copied() {
                    Some((open, _, _)) if open == expected_open => {
                        stack.pop();
                    }
                    Some((open, open_line, open_col)) => {
                        errors.push(FastToolsSyntaxError {
                            line,
                            column: col,
                            end_line: line,
                            end_column: col + 1,
                            message: format!(
                                "Mismatched closing `{}` for `{}` opened at {}:{}",
                                b as char, open as char, open_line, open_col
                            ),
                        });
                    }
                    None => {
                        errors.push(FastToolsSyntaxError {
                            line,
                            column: col,
                            end_line: line,
                            end_column: col + 1,
                            message: format!("Unexpected closing `{}`", b as char),
                        });
                    }
                }
            }
            _ => {}
        }

        i += 1;
        col += 1;
    }

    for (open, open_line, open_col) in stack.into_iter().take(20usize.saturating_sub(errors.len())) {
        errors.push(FastToolsSyntaxError {
            line: open_line,
            column: open_col,
            end_line: open_line,
            end_column: open_col + 1,
            message: format!("Unclosed `{}`", open as char),
        });
    }

    errors
}

pub fn check_syntax_text(file_path: &str, text: &str) -> FastToolsSyntaxResult {
    let Some(lang) = detect_language(file_path) else {
        return FastToolsSyntaxResult {
            checked: false,
            language: None,
            ok: true,
            errors: Vec::new(),
        };
    };

    let clean_text = text.strip_prefix('\u{FEFF}').unwrap_or(text);

    if lang == "json" || lang == "jsonc" {
        let allow_comments = lang == "jsonc";
        let parse_options = jsonc_parser::ParseOptions {
            allow_comments,
            allow_trailing_commas: allow_comments,
            allow_loose_object_property_names: false,
            ..Default::default()
        };
        return match jsonc_parser::parse_to_value(clean_text, &parse_options) {
            Ok(_) => FastToolsSyntaxResult {
                checked: true,
                language: Some(lang.to_string()),
                ok: true,
                errors: Vec::new(),
            },
            Err(err) => FastToolsSyntaxResult {
                checked: true,
                language: Some(lang.to_string()),
                ok: false,
                errors: vec![FastToolsSyntaxError {
                    line: 1,
                    column: 1,
                    end_line: 1,
                    end_column: 1,
                    message: err.to_string(),
                }],
            },
        };
    }

    if lang == "toml" {
        return match clean_text.parse::<toml_edit::DocumentMut>() {
            Ok(_) => FastToolsSyntaxResult {
                checked: true,
                language: Some(lang.to_string()),
                ok: true,
                errors: Vec::new(),
            },
            Err(err) => FastToolsSyntaxResult {
                checked: true,
                language: Some(lang.to_string()),
                ok: false,
                errors: vec![FastToolsSyntaxError {
                    line: 1,
                    column: 1,
                    end_line: 1,
                    end_column: 1,
                    message: err.to_string(),
                }],
            },
        };
    }

    let errors = check_balanced_delimiters(clean_text, lang);
    FastToolsSyntaxResult {
        checked: true,
        language: Some(lang.to_string()),
        ok: errors.is_empty(),
        errors,
    }
}
