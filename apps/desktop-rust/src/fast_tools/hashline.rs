// FILE: hashline.rs
// Purpose: Deterministic xxHash32-based line anchors (L#hh) and 16-char hex file
//          ETags matching `apps/server/src/fastTools/hashline.ts` bit-for-bit.
// Layer: Native Fast Tools subsystem

use xxhash_rust::xxh32::xxh32;

const PRIME32_1: u32 = 0x9e37_79b1;
const BASE36_CHARS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";

/// Trim trailing ASCII horizontal whitespace (' ', '\t', '\r') matching the TS engine.
pub fn trim_trailing_line_whitespace(line: &str) -> &str {
    line.trim_end_matches(|c| c == ' ' || c == '\t' || c == '\r')
}

/// Two-character lowercase base36 hash (`00`..`zz`) of a line ignoring trailing whitespace.
pub fn compute_line_hash(line: &str) -> String {
    let normalized = trim_trailing_line_whitespace(line);
    let digest = xxh32(normalized.as_bytes(), 0);
    let bucket = (digest % 1296) as usize;
    let hi = BASE36_CHARS[bucket / 36] as char;
    let lo = BASE36_CHARS[bucket % 36] as char;
    let mut out = String::with_capacity(2);
    out.push(hi);
    out.push(lo);
    out
}

/// 16-char lowercase hex ETag computed from two independent xxHash32 seeds over raw file bytes.
pub fn compute_file_etag(bytes: &[u8]) -> String {
    let h1 = xxh32(bytes, 0);
    let h2 = xxh32(bytes, PRIME32_1);
    format!("{h1:08x}{h2:08x}")
}

pub fn format_anchor(line_number: usize, line_text: &str) -> String {
    format!("{line_number}#{}", compute_line_hash(line_text))
}

pub fn format_hash_line(line_number: usize, line_text: &str) -> String {
    format!("{line_number}#{}|{line_text}", compute_line_hash(line_text))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedAnchor {
    pub line: usize,
    pub hash: String,
}

pub fn parse_anchor(anchor: &str) -> Option<ParsedAnchor> {
    let (line_part, hash_part) = anchor.split_once('#')?;
    if hash_part.len() != 2
        || !hash_part
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'z').contains(&b))
    {
        return None;
    }
    if line_part == "0" {
        return if hash_part == "00" {
            Some(ParsedAnchor {
                line: 0,
                hash: "00".to_string(),
            })
        } else {
            None
        };
    }
    if line_part.is_empty()
        || line_part.starts_with('0')
        || !line_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let line = line_part.parse::<usize>().ok()?;
    Some(ParsedAnchor {
        line,
        hash: hash_part.to_string(),
    })
}

#[derive(Debug, Clone)]
pub struct SplitFileText {
    pub bom: bool,
    pub eol: &'static str,
    pub trailing_newline: bool,
    pub lines: Vec<String>,
}

pub fn split_file_text(raw: &str) -> SplitFileText {
    let (bom, body) = match raw.strip_prefix('\u{FEFF}') {
        Some(rest) => (true, rest),
        None => (false, raw),
    };
    if body.is_empty() {
        return SplitFileText {
            bom,
            eol: "\n",
            trailing_newline: false,
            lines: Vec::new(),
        };
    }
    let crlf_pos = body.find("\r\n");
    let lf_pos = body.find('\n');
    let eol = match (crlf_pos, lf_pos) {
        (Some(c), Some(l)) if c < l => "\r\n",
        (Some(_), None) => "\r\n",
        _ => "\n",
    };
    let trailing_newline = body.ends_with('\n');
    let trimmed = if trailing_newline {
        body.strip_suffix("\r\n")
            .or_else(|| body.strip_suffix('\n'))
            .unwrap_or(body)
    } else {
        body
    };
    let lines = trimmed
        .split('\n')
        .map(|segment| segment.strip_suffix('\r').unwrap_or(segment).to_string())
        .collect();
    SplitFileText {
        bom,
        eol,
        trailing_newline,
        lines,
    }
}

pub fn join_file_text(parts: &SplitFileText) -> String {
    let mut out = String::new();
    if parts.bom {
        out.push('\u{FEFF}');
    }
    if parts.lines.is_empty() {
        return out;
    }
    for (idx, line) in parts.lines.iter().enumerate() {
        if idx > 0 {
            out.push_str(parts.eol);
        }
        out.push_str(line);
    }
    if parts.trailing_newline {
        out.push_str(parts.eol);
    }
    out
}

pub fn is_likely_binary_bytes(bytes: &[u8]) -> bool {
    let slice = &bytes[..bytes.len().min(8_192)];
    memchr::memchr(0, slice).is_some()
}
