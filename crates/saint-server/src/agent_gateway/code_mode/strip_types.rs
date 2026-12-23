//! Turns a TypeScript snippet into the JavaScript QuickJS runs. Types, interfaces, and casts
//! go away; enums and parameter properties become the code they stand for. Nothing is
//! type-checked, as with TypeScript's `transpileModule`.

use std::path::Path;

use oxc::allocator::Allocator;
use oxc::codegen::{Codegen, CodegenOptions};
use oxc::diagnostics::OxcDiagnostic;
use oxc::parser::Parser;
use oxc::semantic::SemanticBuilder;
use oxc::span::SourceType;
use oxc::transformer::{TransformOptions, Transformer};

/// Stack for a thread that calls [`strip_types`]. The parser recurses without a depth limit
/// and an overflow would abort the server: 64 KiB of `[[[[…` as a type needs up to 128 MiB in
/// a release build and up to 512 MiB in a debug build. Only touched pages use memory.
pub(in crate::agent_gateway) const STACK_BYTES: usize = if cfg!(debug_assertions) { 1024 } else { 256 } * 1024 * 1024;

/// `source` without its types, or the first syntax error. `source` must be one wrapper line
/// followed by the snippet, so that the error names the snippet's own line.
pub(super) fn strip_types(source: &str) -> Result<String, String> {
    let describe = |error: &OxcDiagnostic| {
        let place = error.labels.first().and_then(|label| {
            let number = source.get(..label.offset() as usize)?.matches('\n').count();
            let line = source.lines().nth(number)?.trim();
            Some(format!(
                " at line {number}: {}",
                super::output_guard::clip(line, 120)
            ))
        });
        format!("SyntaxError: {error}{}", place.unwrap_or_default())
    };
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::ts().with_script(true)).parse();
    if let Some(error) = parsed.diagnostics.first() {
        return Err(describe(error));
    }
    let mut program = parsed.program;
    let scoping = SemanticBuilder::new()
        .with_enum_eval(true)
        .build(&program)
        .semantic
        .into_scoping();
    let options = TransformOptions::default();
    let transformed = Transformer::new(&allocator, Path::new("snippet.ts"), &options)
        .build_with_scoping(scoping, &mut program);
    if let Some(error) = transformed.diagnostics.first() {
        return Err(describe(error));
    }
    // Indentation would grow with nesting depth: 64 KiB of `{{{{…` prints as 1 GiB.
    let printed = Codegen::new()
        .with_options(CodegenOptions::minify())
        .build(&program);
    Ok(printed.code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_go_and_syntax_errors_name_their_line() {
        let source = "(async (api) => {\nconst a = api.x<string>(1) as any;\nreturn a!;\n})";
        assert_eq!(
            strip_types(source).unwrap(),
            "(async api=>{const a=api.x(1);return a});"
        );
        let error = strip_types("(async (api) => {\nlet a = 1;\nconst b: = 2;\n})").unwrap_err();
        assert_eq!(
            error,
            "SyntaxError: Unexpected token at line 2: const b: = 2;"
        );
    }

    #[test]
    fn deep_nesting_fits_the_stack_and_stays_small() {
        let depth = saint_script::MAX_CODE_BYTES / 2;
        let nested = move |open: &str, close: &str| {
            format!("({}1{})", open.repeat(depth), close.repeat(depth))
        };
        let sources = [
            nested("[", "]"),
            nested("(", ")"),
            format!("let x: {}", nested("[", "]")),
            format!("{}{}", "{".repeat(depth), "}".repeat(depth)),
            // Unclosed, so twice as deep.
            format!("let x: {}", "[".repeat(2 * depth)),
        ];
        std::thread::Builder::new()
            .stack_size(STACK_BYTES)
            .spawn(move || {
                for source in sources {
                    let size = strip_types(&source).map_or(0, |code| code.len());
                    assert!(size <= source.len() + 8, "{size}");
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
