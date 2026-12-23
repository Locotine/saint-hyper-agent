//! Parses a TypeScript or JavaScript file without the project's own `typescript` package, so a
//! write in a project that has none still learns about its syntax errors.

use oxc::allocator::Allocator;
use oxc::parser::{ParseOptions, Parser};
use oxc::span::SourceType;
use serde_json::{json, Value};

use super::code_mode::PARSER_STACK_BYTES;
use super::fast_file_tools::utf16_line_character;

/// The parser stack is sized for text of this length, however deeply it nests.
const MAX_BYTES: usize = saint_script::MAX_CODE_BYTES;
const MAX_ERRORS: usize = 20;

/// The syntax result of `text`, or `None` when it is too long or not a script `oxc` knows.
pub(super) async fn check(path: &str, language: &str, text: String) -> Option<Value> {
    if text.len() > MAX_BYTES {
        return None;
    }
    let source_type = SourceType::from_path(path).ok()?;
    let language = language.to_owned();
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .stack_size(PARSER_STACK_BYTES)
        .spawn(move || {
            let _ = tx.send(parse(source_type, &language, &text));
        })
        .ok()?;
    rx.await.ok()
}

fn parse(source_type: SourceType, language: &str, text: &str) -> Value {
    // A `.js` file may be a script or a module, and only its project knows which.
    let source_type = if source_type.is_javascript() {
        source_type.with_unambiguous(true).with_jsx(true)
    } else {
        source_type
    };
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, text, source_type)
        .with_options(ParseOptions {
            allow_return_outside_function: true,
            ..ParseOptions::default()
        })
        .parse();
    let place = |byte: usize| {
        let before = text.get(..byte.min(text.len())).unwrap_or(text);
        utf16_line_character(text, before.encode_utf16().count())
    };
    let errors: Vec<Value> = parsed
        .diagnostics
        .iter()
        .take(MAX_ERRORS)
        .map(|error| {
            let (start, end) = error.labels.first().map_or((0, 0), |label| {
                let start = label.offset() as usize;
                (start, start + label.len() as usize)
            });
            let ((line, column), (end_line, end_column)) = (place(start), place(end));
            json!({
                "line": line,
                "column": column,
                "endLine": end_line,
                "endColumn": end_column,
                "message": error.to_string(),
            })
        })
        .collect();
    json!({ "checked": true, "language": language, "ok": errors.is_empty(), "errors": errors })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn result(path: &str, text: &str) -> Value {
        check(path, "x", text.to_owned()).await.unwrap()
    }

    #[tokio::test]
    async fn errors_name_their_place() {
        let bad = result("a.ts", "// é😀\nexport const value: number = ;\n").await;
        assert_eq!(bad["ok"], false, "{bad}");
        assert_eq!(bad["errors"][0]["line"], 2, "{bad}");
        assert_eq!(bad["errors"][0]["column"], 30, "{bad}");
    }

    #[tokio::test]
    async fn valid_files_of_every_kind_pass() {
        for (path, text) in [
            ("a.ts", "export const n = <number>(1 as any);\n"),
            ("a.d.ts", "declare const n: number;\nexport default n;\n"),
            ("a.tsx", "export const A = () => <b>{1}</b>;\n"),
            ("a.jsx", "export const A = () => <b>{1}</b>;\n"),
            ("a.js", "const fs = require('fs');\nreturn <b/>;\n"),
            ("a.js", "import fs from 'fs';\nawait fs.x();\n"),
            ("a.cjs", "module.exports = 010;\n"),
            ("a.mts", "export type A = string;\n"),
        ] {
            let ok = result(path, text).await;
            assert_eq!(ok["ok"], true, "{path}: {ok}");
        }
    }

    #[tokio::test]
    async fn deep_nesting_does_not_overflow_and_long_files_are_left_alone() {
        for unit in ["[", "(", "!", "a?", "if(a)", "x=>", "let x: ["] {
            let text = unit.repeat(MAX_BYTES / unit.len());
            assert_eq!(result("a.ts", &text).await["ok"], false, "{unit}");
        }
        let long = " ".repeat(MAX_BYTES + 1);
        assert!(check("a.ts", "typescript", long).await.is_none());
    }
}
