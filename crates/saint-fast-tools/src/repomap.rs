// FILE: repomap.rs
// Purpose: Personalized PageRank repository map built over pure-Rust structural
//          outlines and identifier reference graphs, binary-searched to fit a
//          compact token budget with zero external C/tree-sitter dependencies.
// Layer: Native Fast Tools subsystem

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;

use super::hashline::{is_likely_binary_bytes, split_file_text};
use super::read::extract_outline;
use super::search::walk_workspace_files;
use super::{
    FastToolsError, FAST_TOOLS_DEFAULT_REPO_MAP_BUDGET_TOKENS,
    FAST_TOOLS_MAX_REPO_MAP_BUDGET_TOKENS,
};

const MAX_REPO_MAP_FILES: usize = 2_000;
const MAX_REPO_MAP_FILE_BYTES: u64 = 512 * 1024;
const PAGERANK_ITERATIONS: usize = 20;
const PAGERANK_DAMPING: f64 = 0.85;
const FOCUS_FILE_WEIGHT: f64 = 5.0;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FastToolsRepoMapRequest {
    pub cwd: String,
    pub budget_tokens: Option<usize>,
    pub focus_paths: Option<Vec<String>>,
    pub glob: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FastToolsRepoMapResponse {
    pub files_scanned: usize,
    pub files_included: usize,
    pub symbols_included: usize,
    pub total_symbols: usize,
    pub truncated: bool,
    pub map: String,
}

#[derive(Debug, Clone)]
struct FileEntry {
    rel_path: String,
    defs: Vec<(String, usize, String)>,
    ident_set: HashSet<String>,
}

fn extract_identifiers(text: &str) -> HashSet<String> {
    let mut set = HashSet::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if i - start >= 3 && i - start <= 80 {
                set.insert(text[start..i].to_string());
            }
        } else {
            i += 1;
        }
    }
    set
}

fn base_symbol_name(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((_, tail)) if !tail.is_empty() => tail,
        _ => name,
    }
}

fn render_top_k(files: &[FileEntry], items: &[(f64, usize, usize)]) -> (String, usize) {
    let mut grouped: BTreeMap<&str, Vec<(usize, &str)>> = BTreeMap::new();
    for &(_, fi, di) in items {
        let f = &files[fi];
        let (_, line_no, ref sig) = f.defs[di];
        grouped
            .entry(f.rel_path.as_str())
            .or_default()
            .push((line_no, sig.as_str()));
    }
    let files_included = grouped.len();
    let mut out = String::new();
    for (path, mut syms) in grouped {
        syms.sort_by_key(|(ln, _)| *ln);
        syms.dedup_by_key(|(ln, _)| *ln);
        out.push_str(path);
        out.push_str(":\n");
        for (ln, sig) in syms {
            out.push_str(&format!("  L{ln}: {sig}\n"));
        }
    }
    (out, files_included)
}

/// The files of a workspace so small that reading all of it costs less than another round of
/// calls: at most `max_files` text files with `max_bytes` together. Hidden files are left out.
pub fn small_workspace_files(
    cwd: &str,
    max_files: usize,
    max_bytes: u64,
) -> Result<Option<Vec<String>>, FastToolsError> {
    let (_, walked) = walk_workspace_files(cwd, None)?;
    let (mut files, mut total) = (Vec::new(), 0);
    for file in walked {
        if file.relative_path.split('/').any(|part| part.starts_with('.')) {
            continue;
        }
        let Ok(bytes) = fs::metadata(&file.absolute_path).map(|meta| meta.len()) else {
            continue;
        };
        total += bytes;
        if files.len() == max_files || total > max_bytes {
            return Ok(None);
        }
        let text = fs::read(&file.absolute_path);
        if text.is_ok_and(|text| !is_likely_binary_bytes(&text)) {
            files.push(file.relative_path);
        }
    }
    Ok(Some(files))
}

pub fn execute_repo_map(
    request: &FastToolsRepoMapRequest,
) -> Result<FastToolsRepoMapResponse, FastToolsError> {
    let budget_tokens = request
        .budget_tokens
        .unwrap_or(FAST_TOOLS_DEFAULT_REPO_MAP_BUDGET_TOKENS)
        .clamp(200, FAST_TOOLS_MAX_REPO_MAP_BUDGET_TOKENS);
    let max_chars = budget_tokens.saturating_mul(4).max(200);

    let (_, walked) = walk_workspace_files(&request.cwd, request.glob.as_deref())?;
    let mut files: Vec<FileEntry> = Vec::new();
    let mut files_scanned = 0usize;

    for wf in walked.into_iter().take(MAX_REPO_MAP_FILES) {
        let Ok(meta) = fs::metadata(&wf.absolute_path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_REPO_MAP_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = fs::read(&wf.absolute_path) else {
            continue;
        };
        if is_likely_binary_bytes(&bytes) {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        files_scanned += 1;
        let split = split_file_text(&text);
        let (lang, _, symbols) = extract_outline(&wf.relative_path, &text, &split.lines);
        if lang.is_none() || symbols.is_empty() {
            continue;
        }
        let defs: Vec<(String, usize, String)> = symbols
            .into_iter()
            .map(|sym| (sym.name, sym.start_line, sym.signature))
            .collect();
        let ident_set = extract_identifiers(&text);
        files.push(FileEntry {
            rel_path: wf.relative_path,
            defs,
            ident_set,
        });
    }

    if files.is_empty() {
        return Ok(FastToolsRepoMapResponse {
            files_scanned,
            files_included: 0,
            symbols_included: 0,
            total_symbols: 0,
            truncated: false,
            map: "(no supported source files with symbols found)".to_string(),
        });
    }

    // Map symbol base name -> defining file indices
    let mut def_index: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, f) in files.iter().enumerate() {
        for (sym_name, _, _) in &f.defs {
            let key = base_symbol_name(sym_name).to_string();
            def_index.entry(key).or_default().push(idx);
        }
    }

    // Directed reference graph: referencing file -> defining file
    let n = files.len();
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut sym_ref_files: HashMap<&str, usize> = HashMap::new();
    for (src_idx, f) in files.iter().enumerate() {
        let mut seen = HashSet::new();
        for ident in &f.ident_set {
            if let Some(targets) = def_index.get(ident) {
                let mut referenced_external = false;
                for &dst_idx in targets {
                    if dst_idx != src_idx {
                        referenced_external = true;
                        if seen.insert(dst_idx) {
                            adj[src_idx].push(dst_idx);
                        }
                    }
                }
                if referenced_external {
                    *sym_ref_files.entry(ident.as_str()).or_insert(0) += 1;
                }
            }
        }
    }

    let focus_set: HashSet<String> = request
        .focus_paths
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|p| {
            let normalized = p.trim().replace('\\', "/");
            normalized
                .strip_prefix("./")
                .unwrap_or(&normalized)
                .to_string()
        })
        .collect();

    let mut personalization = vec![1.0_f64; n];
    if !focus_set.is_empty() {
        for (i, f) in files.iter().enumerate() {
            if focus_set.contains(&f.rel_path) {
                personalization[i] = FOCUS_FILE_WEIGHT;
            }
        }
    }
    let p_sum: f64 = personalization.iter().sum();
    for p in &mut personalization {
        *p /= p_sum.max(1e-9);
    }

    let mut rank = personalization.clone();
    for _ in 0..PAGERANK_ITERATIONS {
        let mut next = vec![0.0_f64; n];
        let mut dangling = 0.0_f64;
        for (i, neighbors) in adj.iter().enumerate() {
            if neighbors.is_empty() {
                dangling += rank[i];
            } else {
                let share = PAGERANK_DAMPING * rank[i] / (neighbors.len() as f64);
                for &dst in neighbors {
                    next[dst] += share;
                }
            }
        }
        for i in 0..n {
            next[i] +=
                (1.0 - PAGERANK_DAMPING + PAGERANK_DAMPING * dangling) * personalization[i];
        }
        rank = next;
    }

    let mut ranked_symbols: Vec<(f64, usize, usize)> = Vec::new();
    for (fi, f) in files.iter().enumerate() {
        for (di, (name, _, _)) in f.defs.iter().enumerate() {
            let key = base_symbol_name(name);
            let ref_count = *sym_ref_files.get(key).unwrap_or(&0) as f64;
            let boost = 1.0 + ref_count.ln_1p();
            ranked_symbols.push((rank[fi] * boost, fi, di));
        }
    }
    ranked_symbols.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| files[a.1].rel_path.cmp(&files[b.1].rel_path))
            .then_with(|| a.2.cmp(&b.2))
    });

    let total_symbols = ranked_symbols.len();
    let mut lo = 0usize;
    let mut hi = total_symbols;
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let (rendered, _) = render_top_k(&files, &ranked_symbols[..mid]);
        if rendered.len() <= max_chars {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }

    let count = lo.max(1).min(total_symbols);
    let (map, files_included) = render_top_k(&files, &ranked_symbols[..count]);

    Ok(FastToolsRepoMapResponse {
        files_scanned,
        files_included,
        symbols_included: count,
        total_symbols,
        truncated: count < total_symbols,
        map,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn ranks_referenced_symbols_and_respects_budget() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "saint-repomap-test-{}-{nanos}",
            std::process::id()
        ));
        let src = dir.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("core.ts"),
            "export function computeTotal(a: number): number {\n  return a * 2;\n}\nexport function unusedHelper(): void {}\n",
        )
        .unwrap();
        fs::write(
            src.join("app.ts"),
            "import { computeTotal } from './core';\nexport function runApp() {\n  return computeTotal(21);\n}\n",
        )
        .unwrap();
        fs::write(
            src.join("cli.ts"),
            "import { computeTotal } from './core';\nexport function runCli() {\n  return computeTotal(10);\n}\n",
        )
        .unwrap();

        let res = execute_repo_map(&FastToolsRepoMapRequest {
            cwd: dir.to_string_lossy().into_owned(),
            budget_tokens: Some(500),
            focus_paths: None,
            glob: None,
        })
        .unwrap();

        let _ = fs::remove_dir_all(&dir);

        assert_eq!(res.files_scanned, 3);
        assert!(res.symbols_included >= 3);
        assert!(res.map.contains("src/core.ts:"));
        assert!(res.map.contains("computeTotal"));
        assert!(res.map.contains("runApp"));
    }
}
