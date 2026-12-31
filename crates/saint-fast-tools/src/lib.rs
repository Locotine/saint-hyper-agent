// FILE: mod.rs
// Purpose: Native Rust Fast Tools engine modules and wire-compatible types
//          matching `packages/contracts/src/fastTools.ts`.
// Layer: Native Fast Tools subsystem

pub mod hashline;
pub mod patch;
pub mod paths;
pub mod read;
mod references;
pub mod replace;
pub mod repomap;
pub mod search;
pub mod structured;
pub mod syntax;
pub mod write;

use serde::{Deserialize, Serialize};

pub const FAST_TOOLS_PROTOCOL_VERSION: u32 = 1;
pub const FAST_TOOLS_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub const FAST_TOOLS_MAX_WRITE_BYTES: usize = 1024 * 1024;
pub const FAST_TOOLS_MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
pub const FAST_TOOLS_MAX_READ_LINES: usize = 500;
pub const FAST_TOOLS_DEFAULT_READ_LINES: usize = 200;
/// A file with fewer lines, and at most as many bytes as the next limit, is read whole.
pub const FAST_TOOLS_WHOLE_FILE_LINES: usize = 400;
pub const FAST_TOOLS_WHOLE_FILE_BYTES: usize = 64 * 1024;
pub const FAST_TOOLS_MAX_SEARCH_LIMIT: usize = 200;
pub const FAST_TOOLS_DEFAULT_SEARCH_LIMIT: usize = 50;
pub const FAST_TOOLS_MAX_SEARCH_CONTEXT: usize = 3;
pub const FAST_TOOLS_MAX_EDITS_PER_PATCH: usize = 200;
pub const FAST_TOOLS_MAX_REPLACE_FILES: usize = 200;
pub const FAST_TOOLS_MAX_STRUCTURED_OPS: usize = 100;
pub const FAST_TOOLS_DEFAULT_REPO_MAP_BUDGET_TOKENS: usize = 1_500;
pub const FAST_TOOLS_MAX_REPO_MAP_BUDGET_TOKENS: usize = 8_000;
pub const FAST_TOOLS_MAX_SEARCH_LINE_CHARS: usize = 240;

#[derive(Debug, Clone)]
pub struct FastToolsError {
    pub code: &'static str,
    pub message: String,
}

impl FastToolsError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for FastToolsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for FastToolsError {}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FastToolsErrorPayload {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FastToolsOutlineSymbol {
    pub kind: String,
    pub name: String,
    pub signature: String,
    pub start_line: usize,
    pub end_line: usize,
    pub anchor: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FastToolsSyntaxError {
    pub line: usize,
    pub column: usize,
    pub end_line: usize,
    pub end_column: usize,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FastToolsSyntaxResult {
    pub checked: bool,
    pub language: Option<String>,
    pub ok: bool,
    pub errors: Vec<FastToolsSyntaxError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FastToolsAnchorWindow {
    pub anchor: String,
    pub reason: String,
    pub start_line: usize,
    pub end_line: usize,
    pub lines: Vec<String>,
}
