// FILE: repomap.rs
// Purpose: Personalized PageRank repository map built over pure-Rust structural
//          outlines and the references between files, binary-searched to fit a
//          compact token budget with zero external C/tree-sitter dependencies.
// Layer: Native Fast Tools subsystem

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;

use super::hashline::{is_likely_binary_bytes, split_file_text};
use super::read::extract_outline;
use super::references::{Family, Mentions, Resolver, Source};
use super::search::walk_workspace_files;
use super::syntax::detect_language;
use super::{
    FastToolsError, FAST_TOOLS_DEFAULT_REPO_MAP_BUDGET_TOKENS,
    FAST_TOOLS_MAX_REPO_MAP_BUDGET_TOKENS,
};

const MAX_REPO_MAP_FILES: usize = 10_000;
const MAX_REPO_MAP_FILE_BYTES: u64 = 512 * 1024;
const PAGERANK_ITERATIONS: usize = 20;
const PAGERANK_DAMPING: f64 = 0.85;
const FOCUS_FILE_WEIGHT: f64 = 5.0;
/// What a symbol counts that no other file names.
const UNUSED_SYMBOL_WEIGHT: f64 = 0.1;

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

#[derive(Debug)]
struct Symbol {
    name: String,
    line: usize,
    signature: String,
    /// Another file can mean this symbol when it uses the name.
    shared: bool,
    /// It says nothing its file or another symbol does not: a module, an `impl` block, a second
    /// declaration of one name, or a test.
    noise: bool,
}

#[derive(Debug)]
struct FileEntry {
    rel_path: String,
    family: Family,
    symbols: Vec<Symbol>,
    mentions: Mentions,
}

impl FileEntry {
    fn read(rel_path: String, family: Family, text: &str) -> Self {
        let lines = split_file_text(text).lines;
        let (_, _, outline) = extract_outline(&rel_path, text, &lines);
        let marks_exports = family == Family::JavaScript && marks_exports(&lines);
        let exported: HashSet<String> = outline
            .iter()
            .filter(|symbol| symbol.signature.starts_with("export"))
            .map(|symbol| symbol.name.clone())
            .collect();
        // Rust keeps unit tests in the file they are for.
        let tests: Vec<(usize, usize)> = outline
            .iter()
            .filter(|s| family == Family::Rust && s.kind == "mod" && is_test_name(&s.name))
            .map(|s| (s.start_line, s.end_line))
            .collect();
        let in_tests = |line: usize| tests.iter().any(|(start, end)| (*start..=*end).contains(&line));
        let code: String = lines
            .iter()
            .enumerate()
            .filter(|(at, _)| !in_tests(at + 1))
            .flat_map(|(_, line)| [line.as_str(), "\n"])
            .collect();
        let whole_file_tests = is_test_path(&rel_path);
        let mut seen = HashSet::new();
        let symbols = outline
            .into_iter()
            .map(|symbol| Symbol {
                shared: match family {
                    Family::Rust => symbol.signature.starts_with("pub"),
                    Family::JavaScript => {
                        let owner = symbol.name.split('.').next().unwrap_or_default();
                        !marks_exports || exported.contains(owner)
                    }
                    Family::Python => true,
                },
                noise: whole_file_tests
                    || in_tests(symbol.start_line)
                    || matches!(symbol.kind.as_str(), "mod" | "impl")
                    || !seen.insert(symbol.name.clone()),
                name: symbol.name,
                line: symbol.start_line,
                signature: symbol.signature,
            })
            .collect();
        Self {
            mentions: Mentions::read(&code, family),
            rel_path,
            family,
            symbols,
        }
    }
}

/// An ES module that neither lists its exports (`export { a }`) nor names a default one.
fn marks_exports(lines: &[String]) -> bool {
    let starts = |starts: &[&str]| {
        lines
            .iter()
            .any(|line| starts.iter().any(|start| line.starts_with(start)))
    };
    starts(&["import ", "export "]) && !starts(&["export {", "export default "])
}

fn is_test_name(name: &str) -> bool {
    let mut words = name.split(['_', '.', '-']);
    words.any(|word| matches!(word, "test" | "tests" | "spec" | "browser" | "e2e" | "stories"))
}

fn is_test_path(path: &str) -> bool {
    let (folders, file) = path.rsplit_once('/').unwrap_or(("", path));
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    // `browser.ts` alone is a name, and `x.browser.tsx` a test.
    let marked = match stem.split_once(['.', '_', '-']) {
        Some((_, rest)) => is_test_name(rest) || stem.starts_with("test_"),
        None => matches!(stem, "test" | "tests" | "conftest"),
    };
    let of_tests = |folder| matches!(folder, "test" | "tests" | "__tests__" | "e2e" | "fixtures" | "benches");
    marked || folders.split('/').any(of_tests)
}

fn family_of(path: &str) -> Option<Family> {
    match detect_language(path)? {
        "typescript" | "tsx" | "javascript" | "jsx" => Some(Family::JavaScript),
        "rust" => Some(Family::Rust),
        "python" => Some(Family::Python),
        _ => None,
    }
}

/// A file or folder to rank first, written like the walked paths.
fn focus_path(path: &str) -> String {
    let path = path.trim().replace('\\', "/");
    path.trim_start_matches("./")
        .trim_end_matches('/')
        .to_string()
}

/// A symbol with its place in the map: the lowest tier first, then the highest score.
struct Ranked {
    tier: u8,
    score: f64,
    file: usize,
    symbol: usize,
}

fn render_top_k(files: &[FileEntry], items: &[Ranked]) -> (String, usize) {
    let mut grouped: BTreeMap<&str, Vec<(usize, &str)>> = BTreeMap::new();
    for &Ranked { file: fi, symbol: di, .. } in items {
        let f = &files[fi];
        let symbol = &f.symbols[di];
        grouped
            .entry(f.rel_path.as_str())
            .or_default()
            .push((symbol.line, symbol.signature.as_str()));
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

    let focus: Vec<String> = request
        .focus_paths
        .iter()
        .flatten()
        .map(|p| focus_path(p))
        .collect();
    let in_focus = |path: &str| {
        focus.iter().any(|focus| {
            path.strip_prefix(focus.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
    };
    // Pictures and texts do not count towards the limit, and it never cuts what was asked for.
    let mut sources: Vec<_> = walked
        .into_iter()
        .filter_map(|file| Some((family_of(&file.relative_path)?, file)))
        .collect();
    sources.sort_by_key(|(_, file)| !in_focus(&file.relative_path));

    for (family, wf) in sources.into_iter().take(MAX_REPO_MAP_FILES) {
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
        files.push(FileEntry::read(wf.relative_path, family, &text));
    }

    if files.iter().all(|file| file.symbols.is_empty()) {
        return Ok(FastToolsRepoMapResponse {
            files_scanned,
            files_included: 0,
            symbols_included: 0,
            total_symbols: 0,
            truncated: false,
            map: "(no supported source files with symbols found)".to_string(),
        });
    }

    let sources: Vec<Source> = files
        .iter()
        .map(|file| Source {
            path: &file.rel_path,
            family: file.family,
            mentions: &file.mentions,
            symbols: file
                .symbols
                .iter()
                .rev()
                .map(|symbol| (symbol.name.as_str(), symbol.shared))
                .collect(),
        })
        .collect();
    let resolver = Resolver::new(&sources);
    // Directed reference graph: referencing file -> declaring file. What a test uses says little
    // about what matters in the program.
    let n = files.len();
    let mut adj: Vec<HashMap<usize, f64>> = vec![HashMap::new(); n];
    let mut references: HashMap<(usize, &str), f64> = HashMap::new();
    for (from, file) in files.iter().enumerate() {
        if is_test_path(&file.rel_path) {
            continue;
        }
        for (to, name) in resolver.used_by(from) {
            *adj[from].entry(to).or_default() += 1.0;
            *references.entry((to, name)).or_default() += 1.0;
        }
    }

    let focused: Vec<bool> = files.iter().map(|f| in_focus(&f.rel_path)).collect();
    let weight = |focused: &bool| if *focused { FOCUS_FILE_WEIGHT } else { 1.0 };
    let mut personalization: Vec<f64> = focused.iter().map(weight).collect();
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
                let total: f64 = neighbors.values().sum();
                for (&dst, weight) in neighbors {
                    next[dst] += PAGERANK_DAMPING * rank[i] * weight / total;
                }
            }
        }
        for i in 0..n {
            next[i] +=
                (1.0 - PAGERANK_DAMPING + PAGERANK_DAMPING * dangling) * personalization[i];
        }
        rank = next;
    }

    let mut ranked_symbols: Vec<Ranked> = Vec::new();
    for (fi, f) in files.iter().enumerate() {
        let mut of_file: Vec<Ranked> = Vec::with_capacity(f.symbols.len());
        for (di, symbol) in f.symbols.iter().enumerate() {
            let used = references.get(&(fi, symbol.name.as_str())).copied().unwrap_or(0.0);
            of_file.push(Ranked {
                // What is asked for, what others use, what they could use, and the rest.
                tier: match (focused[fi], symbol.noise) {
                    (true, noise) => u8::from(noise),
                    (false, true) => 5,
                    (false, false) if used > 0.0 => 2,
                    (false, false) => 4 - u8::from(symbol.shared),
                },
                score: rank[fi] * (UNUSED_SYMBOL_WEIGHT + used.ln_1p()),
                file: fi,
                symbol: di,
            });
        }
        of_file.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.symbol.cmp(&b.symbol)));
        // Each further symbol of a file counts less, so that one file does not fill the map.
        for (place, symbol) in of_file.iter_mut().enumerate() {
            symbol.score /= (place + 1) as f64;
        }
        ranked_symbols.append(&mut of_file);
    }
    ranked_symbols.sort_by(|a, b| {
        a.tier
            .cmp(&b.tier)
            .then_with(|| b.score.total_cmp(&a.score))
            .then_with(|| files[a.file].rel_path.cmp(&files[b.file].rel_path))
            .then_with(|| a.symbol.cmp(&b.symbol))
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

    #[test]
    fn pictures_do_not_push_out_code_and_the_focus_comes_first() {
        let dir = std::env::temp_dir().join(format!("saint-repomap-{}", uuid::Uuid::new_v4()));
        for folder in ["assets", "src/lib", "src/zone/inner", "src/zone2"] {
            fs::create_dir_all(dir.join(folder)).unwrap();
        }
        for n in 0..MAX_REPO_MAP_FILES + 1 {
            fs::write(dir.join(format!("assets/{n}.svg")), "").unwrap();
        }
        for n in 0..30 {
            let text = format!(
                "pub struct Kind{n};\nimpl Kind{n} {{\n    pub fn new() -> Self {{\n        crate::zone::helper::helper_everyone_calls()\n    }}\n}}\n"
            );
            fs::write(dir.join(format!("src/lib/k{n:02}.rs")), text).unwrap();
        }
        fs::write(
            dir.join("src/zone/helper.rs"),
            "pub fn helper_everyone_calls() {}\n",
        )
        .unwrap();
        fs::write(
            dir.join("src/zone/inner/quiet.rs"),
            "pub fn nobody_calls_this() {}\n",
        )
        .unwrap();
        fs::write(
            dir.join("src/zone2/other.rs"),
            "pub fn beside_the_focus() {}\nfn helper_everyone_calls() {}\n",
        )
        .unwrap();
        for n in 0..3 {
            let text = format!("import {{ x }} from 'x';\nconst both = () => x;\n[both].push({n});\n");
            fs::write(dir.join(format!("web{n}.test.ts")), text).unwrap();
        }
                let class = "export class Shelf {\n  push(item: string): void {}\n}\n";
        fs::write(dir.join("shelf.ts"), class).unwrap();
        let button = "const Button = () => 1;\nexport { Button };\n";
        fs::write(dir.join("button.ts"), button).unwrap();
        let page = "import { Button } from './button';\nexport const page = Button();\n";
        fs::write(dir.join("page.ts"), page).unwrap();
        fs::write(dir.join("src/lib.rs"), "mod zone;\n").unwrap();
        let map = |focus: Option<&str>| {
            execute_repo_map(&FastToolsRepoMapRequest {
                cwd: dir.to_string_lossy().into_owned(),
                budget_tokens: Some(200),
                focus_paths: focus.map(|path| vec![path.to_string()]),
                glob: None,
            })
            .unwrap()
        };
        let plain = map(None);
        let (file, folder) = (map(Some("src/zone/inner/quiet.rs")), map(Some("./src/zone/")));
        let _ = fs::remove_dir_all(&dir);

                assert_eq!(plain.files_scanned, 40);
        // An array's `push` is not the class's.
        assert!(!plain.map.contains("push("), "{}", plain.map);
        // What everyone uses is in; a name that every file defines does not crowd it out.
        assert!(plain.map.contains("helper_everyone_calls"), "{}", plain.map);
        assert!(!plain.map.contains("nobody_calls_this"), "{}", plain.map);
        // Another file cannot mean a private function of the same name.
        assert!(!plain.map.contains("src/zone2/other.rs"), "{}", plain.map);
        assert!(!plain.map.contains("both"), "{}", plain.map);
        assert!(plain.map.contains("button.ts"), "{}", plain.map);
        assert!(file.map.contains("nobody_calls_this"), "{}", file.map);
        assert!(folder.map.contains("nobody_calls_this"), "{}", folder.map);
        assert!(
            folder.map.contains("helper_everyone_calls"),
            "{}",
            folder.map
        );
    }
}
