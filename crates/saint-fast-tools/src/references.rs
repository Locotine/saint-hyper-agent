// FILE: references.rs
// Purpose: What the code of one file uses of the others: names it imports or reaches by a
//          module path, followed to the file that declares them. A word in a comment, in a
//          text or of another package that merely looks the same does not count.
// Layer: Native Fast Tools subsystem

use std::collections::{HashMap, HashSet};

/// How many re-exports are followed from an import to the declaration.
const MAX_HOPS: usize = 6;

/// Methods of the languages' own types: `list.push(x)` says nothing about a class with a `push`.
const COMMON_METHODS: &[&str] = &[
    "add",
    "all",
    "and_then",
    "any",
    "append",
    "apply",
    "as_bytes",
    "as_mut",
    "as_ref",
    "as_str",
    "at",
    "bind",
    "borrow",
    "call",
    "catch",
    "chain",
    "clear",
    "clone",
    "close",
    "cmp",
    "collect",
    "concat",
    "contains",
    "copy",
    "count",
    "default",
    "delete",
    "drain",
    "drop",
    "emit",
    "end",
    "entries",
    "entry",
    "eq",
    "every",
    "exec",
    "expect",
    "extend",
    "fill",
    "filter",
    "finally",
    "find",
    "first",
    "flush",
    "fmt",
    "forEach",
    "from",
    "get",
    "get_mut",
    "has",
    "hash",
    "includes",
    "index",
    "insert",
    "into",
    "into_iter",
    "is_empty",
    "items",
    "iter",
    "iter_mut",
    "join",
    "keys",
    "kill",
    "last",
    "len",
    "length",
    "lines",
    "lock",
    "map",
    "match",
    "max",
    "min",
    "name",
    "new",
    "next",
    "off",
    "ok",
    "on",
    "open",
    "parse",
    "path",
    "poll",
    "pop",
    "position",
    "push",
    "push_str",
    "put",
    "read",
    "recv",
    "remove",
    "replace",
    "reset",
    "retain",
    "reverse",
    "run",
    "send",
    "set",
    "shift",
    "size",
    "slice",
    "some",
    "sort",
    "spawn",
    "splice",
    "split",
    "start",
    "stop",
    "take",
    "test",
    "text",
    "then",
    "toString",
    "to_owned",
    "to_string",
    "trim",
    "unwrap",
    "update",
    "value",
    "values",
    "wait",
    "with",
    "write",
];

/// The languages symbols are read from; files of one family can refer to each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Family {
    JavaScript,
    Rust,
    Python,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Token<'a> {
    Word(&'a str),
    /// What stands between the quotes of a text.
    Text(&'a str),
    Mark(u8),
}
use Token::{Mark, Text, Word};

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') || byte >= 0x80
}

fn line_end(bytes: &[u8], from: usize) -> usize {
    let rest = &bytes[from.min(bytes.len())..];
    from + rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len())
}

/// Where the text goes on after the quote at `at`, and what it says. `None` if it does not end.
fn quoted(bytes: &[u8], at: usize, family: Family) -> Option<(usize, usize, usize)> {
    let quote = bytes[at];
    let triple = family == Family::Python && bytes[at..].starts_with(&[quote; 3]);
    let width = if triple { 3 } else { 1 };
    let mut i = at + width;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b'\n' if !triple && family != Family::Rust => return None,
            b if b == quote && (!triple || bytes[i..].starts_with(&[quote; 3])) => {
                return Some((at + width, i, i + width));
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// The end of a template literal's text: after its closing quote, or inside the next `${`.
fn template_end(bytes: &[u8], mut i: usize, open: &mut Vec<usize>) -> usize {
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b'`' => return i + 1,
            b'$' if bytes.get(i + 1) == Some(&b'{') => {
                open.push(0);
                return i + 2;
            }
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

/// The end of a regular expression that starts at `at`, unless that is a division.
fn regex_end(bytes: &[u8], at: usize, before: Option<&Token<'_>>) -> Option<usize> {
    let expected = match before {
        None => true,
        Some(Mark(mark)) => b"(,=:[!&|?{;+>".contains(mark),
        Some(Word(word)) => matches!(*word, "return" | "typeof" | "case"),
        Some(Text(_)) => false,
    };
    let (mut i, mut class) = (at + 1, false);
    while expected && i < bytes.len() && bytes[i] != b'\n' {
        match bytes[i] {
            b'\\' => i += 1,
            b'[' => class = true,
            b']' => class = false,
            b'/' if !class => return Some(i + 1),
            _ => {}
        }
        i += 1;
    }
    None
}

fn comment_end(bytes: &[u8], at: usize, nests: bool) -> usize {
    let (mut i, mut depth) = (at + 2, 1);
    while i < bytes.len() {
        if bytes[i..].starts_with(b"*/") {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
        } else if nests && bytes[i..].starts_with(b"/*") {
            depth += 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    bytes.len()
}

/// The end of a Rust character or lifetime at `at`.
fn tick_end(bytes: &[u8], at: usize) -> usize {
    if bytes.get(at + 1) == Some(&b'\\') {
        let rest = bytes.get(at + 3..).unwrap_or_default();
        return at + 4 + rest.iter().position(|b| *b == b'\'').unwrap_or(rest.len());
    }
    let mut end = at + 2;
    while bytes.get(end).is_some_and(|b| b & 0xC0 == 0x80) {
        end += 1;
    }
    if bytes.get(end) == Some(&b'\'') {
        return end + 1;
    }
    let name = bytes[at + 1..].iter().take_while(|b| is_word(**b)).count();
    at + 1 + name
}

/// The end of the raw Rust text whose `r` was just read, or `None` if none follows.
fn raw_end(bytes: &[u8], at: usize) -> Option<usize> {
    let hashes = bytes[at..].iter().take_while(|b| **b == b'#').count();
    if bytes.get(at + hashes) != Some(&b'"') {
        return None;
    }
    let mut close = vec![b'"'];
    close.resize(hashes + 1, b'#');
    let start = at + hashes + 1;
    let end = bytes[start..].windows(close.len()).position(|w| w == close);
    Some(end.map_or(bytes.len(), |end| start + end + close.len()))
}

/// The code of a file without its comments.
fn tokens(text: &str, family: Family) -> Vec<Token<'_>> {
    let bytes = text.as_bytes();
    let (js, rust) = (family == Family::JavaScript, family == Family::Rust);
    let mut out = Vec::new();
    // The braces open inside each `${…}`.
    let mut templates: Vec<usize> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let (byte, next) = (bytes[i], bytes.get(i + 1).copied());
        if byte.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if family == Family::Python {
            if byte == b'#' {
                i = line_end(bytes, i);
                continue;
            }
        } else if byte == b'/' && next == Some(b'/') {
            i = line_end(bytes, i);
            continue;
        } else if byte == b'/' && next == Some(b'*') {
            i = comment_end(bytes, i, rust);
            continue;
        }
        if is_word(byte) {
            let end = i + bytes[i..].iter().take_while(|b| is_word(**b)).count();
            let word = &text[i..end];
            i = end;
            if rust && matches!(word, "r" | "br" | "cr") {
                if let Some(end) = raw_end(bytes, i) {
                    i = end;
                    continue;
                }
            }
            if !byte.is_ascii_digit() {
                out.push(Word(word));
            }
            continue;
        }
        match byte {
            b'`' if js => {
                i = template_end(bytes, i + 1, &mut templates);
                continue;
            }
            b'}' if templates.last() == Some(&0) => {
                templates.pop();
                i = template_end(bytes, i + 1, &mut templates);
                continue;
            }
            b'{' | b'}' => {
                if let Some(open) = templates.last_mut() {
                    *open = if byte == b'{' { *open + 1 } else { *open - 1 };
                }
            }
            b'\'' if rust => {
                i = tick_end(bytes, i);
                continue;
            }
            b'"' | b'\'' => {
                // An apostrophe in the text of a JSX element does not open anything.
                if let Some((start, end, after)) = quoted(bytes, i, family) {
                    out.push(Text(&text[start..end]));
                    i = after;
                    continue;
                }
            }
            b'/' if js => {
                if let Some(end) = regex_end(bytes, i, out.last()) {
                    i = end;
                    continue;
                }
            }
            _ => {}
        }
        out.push(Mark(byte));
        i += 1;
    }
    out
}

/// What one import statement takes from where.
#[derive(Debug, Default, PartialEq)]
struct Import {
    from: String,
    names: Vec<String>,
    /// It takes the module as a whole, so any name of it that the file says is used.
    whole: bool,
    /// Other files get these names from this one.
    passes_on: bool,
}

/// What a file says about others.
#[derive(Debug, Default)]
pub(super) struct Mentions {
    words: HashSet<String>,
    /// Words after a dot.
    members: HashSet<String>,
    imports: Vec<Import>,
    /// Rust: `use` leaves and paths in the code. A `*` ends a glob.
    uses: Vec<Vec<String>>,
    paths: HashSet<Vec<String>>,
}

impl Mentions {
    pub fn read(text: &str, family: Family) -> Self {
        let tokens = tokens(text, family);
        let mut found = Self::default();
        for (at, token) in tokens.iter().enumerate() {
            if let Word(word) = token {
                found.words.insert(word.to_string());
                if at > 0 && tokens[at - 1] == Mark(b'.') {
                    found.members.insert(word.to_string());
                }
            }
        }
        match family {
            Family::JavaScript => found.imports = javascript_imports(&tokens),
            Family::Python => found.imports = python_imports(&tokens),
            Family::Rust => (found.uses, found.paths) = rust_paths(&tokens),
        }
        found
    }
}

/// The names of an import or export list from `at` on, up to its `from "…"`.
fn listed(tokens: &[Token<'_>], at: usize) -> Option<Import> {
    let mut found = Import::default();
    for (i, token) in tokens.iter().enumerate().skip(at) {
        let next = tokens.get(i + 1);
        match token {
            Word("from") if matches!(next, Some(Text(_))) => {
                let Some(Text(from)) = next else { return None };
                found.from = from.to_string();
                return Some(found);
            }
            Word("as") if tokens[i - 1] != Mark(b'{') && tokens[i - 1] != Mark(b',') => {}
            Word("type") if matches!(next, Some(Word(_) | Mark(b'{' | b'*'))) => {}
            // The name after `as` is the file's own.
            Word(_) if i > at && tokens[i - 1] == Word("as") => {}
            Word(name) => found.names.push(name.to_string()),
            Mark(b'*') => found.whole = true,
            Mark(b'{' | b'}' | b',') => {}
            _ => return None,
        }
    }
    None
}

fn javascript_imports(tokens: &[Token<'_>]) -> Vec<Import> {
    let mut found = Vec::new();
    for (at, token) in tokens.iter().enumerate() {
        if at > 0 && tokens[at - 1] == Mark(b'.') {
            continue;
        }
        match (token, tokens.get(at + 1), tokens.get(at + 2)) {
            (Word("import" | "require"), Some(Mark(b'(')), Some(Text(from))) => {
                found.push(Import {
                    from: from.to_string(),
                    whole: true,
                    ..Import::default()
                });
            }
            (Word("import"), Some(_), _) => found.extend(listed(tokens, at + 1)),
            (Word("export"), Some(Mark(b'{' | b'*') | Word("type")), _) => {
                if let Some(import) = listed(tokens, at + 1) {
                    found.push(Import {
                        passes_on: true,
                        ..import
                    });
                }
            }
            _ => {}
        }
    }
    found
}

/// `a.b` from `at` on as `a/b`, with a dot for each leading one, and where it ends.
fn python_module(tokens: &[Token<'_>], mut at: usize) -> (String, usize) {
    let mut module = String::new();
    while tokens.get(at) == Some(&Mark(b'.')) {
        module.push('.');
        at += 1;
    }
    if !module.is_empty() {
        module.push('/');
    }
    while let Some(Word(word)) = tokens.get(at).filter(|word| **word != Word("import")) {
        module.push_str(word);
        at += 1;
        if tokens.get(at) != Some(&Mark(b'.')) {
            break;
        }
        module.push('/');
        at += 1;
    }
    (module, at)
}

fn python_imports(tokens: &[Token<'_>]) -> Vec<Import> {
    let mut found = Vec::new();
    let mut at = 0;
    while at < tokens.len() {
        let first = tokens[at];
        at += 1;
        if first == Word("import") {
            let (from, end) = python_module(tokens, at);
            found.push(Import {
                from,
                whole: true,
                ..Import::default()
            });
            at = end;
        } else if first == Word("from") {
            let (from, end) = python_module(tokens, at);
            if tokens.get(end) != Some(&Word("import")) {
                continue;
            }
            let mut import = Import {
                from,
                passes_on: true,
                ..Import::default()
            };
            at = end + 1;
            let brackets = tokens.get(at) == Some(&Mark(b'('));
            at += usize::from(brackets);
            // Line ends are not tokens, so a name that follows another begins the next statement.
            loop {
                match tokens.get(at) {
                    Some(Word(name)) => import.names.push(name.to_string()),
                    Some(Mark(b'*')) => import.whole = true,
                    _ => break,
                }
                at += 1;
                if tokens.get(at) == Some(&Word("as")) {
                    at += 2;
                }
                if tokens.get(at) != Some(&Mark(b',')) {
                    break;
                }
                at += 1;
            }
            found.push(import);
        }
    }
    found
}

/// The leaves of the `use` items, and the paths the rest of the code says.
fn rust_paths(tokens: &[Token<'_>]) -> (Vec<Vec<String>>, HashSet<Vec<String>>) {
    let (mut uses, mut paths) = (Vec::new(), HashSet::new());
    let colons = |at: usize| tokens.get(at..at + 2) == Some(&[Mark(b':'), Mark(b':')]);
    let mut at = 0;
    while at < tokens.len() {
        let Word(word) = tokens[at] else {
            at += 1;
            continue;
        };
        at += 1;
        if word == "use" {
            let (mut outer, mut path): (Vec<Vec<String>>, Vec<String>) = (Vec::new(), Vec::new());
            // Whether `path` got a name since the last leaf.
            let mut open = false;
            while let Some(token) = tokens.get(at) {
                at += 1;
                match token {
                    Word("as") => at += 1,
                    Word(name) => {
                        path.push(name.to_string());
                        open = true;
                    }
                    Mark(b'*') => {
                        path.push("*".into());
                        open = true;
                    }
                    Mark(b'{') => {
                        outer.push(path.clone());
                        open = false;
                    }
                    Mark(end @ (b',' | b'}' | b';')) => {
                        if std::mem::take(&mut open) {
                            // `a::{self}` is `a`.
                            if path.len() > 1 && path.last().is_some_and(|name| name == "self") {
                                path.pop();
                            }
                            uses.push(path.clone());
                        }
                        match end {
                            b',' => path = outer.last().cloned().unwrap_or_default(),
                            b'}' => path = outer.pop().unwrap_or_default(),
                            _ => break,
                        }
                    }
                    _ => {}
                }
            }
            continue;
        }
        let mut path = vec![word.to_string()];
        while colons(at) {
            let Some(Word(name)) = tokens.get(at + 2) else {
                break;
            };
            path.push(name.to_string());
            at += 3;
        }
        if path.len() > 1 {
            // `module::Type::new` uses the type too.
            if path.len() > 2 {
                paths.insert(path[..path.len() - 1].to_vec());
            }
            paths.insert(path);
        }
    }
    (uses, paths)
}

/// One file as others see it.
pub(super) struct Source<'a> {
    pub path: &'a str,
    pub family: Family,
    pub mentions: &'a Mentions,
    /// Its symbols, methods as `Type.method`: whether other files may use each.
    pub symbols: HashMap<&'a str, bool>,
}

fn without_extension(path: &str) -> &str {
    let known = [
        "ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts", "rs", "py", "pyi",
    ];
    match path.rsplit_once('.') {
        Some((stem, extension)) if known.contains(&extension) => {
            stem.strip_suffix(".d").unwrap_or(stem)
        }
        _ => path,
    }
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn last(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn ends_with_path(path: &str, tail: &str) -> bool {
    path.strip_suffix(tail)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with('/'))
}

/// How many folders two paths share.
fn closeness(a: &str, b: &str) -> usize {
    a.split('/')
        .zip(b.split('/'))
        .take_while(|(a, b)| a == b)
        .count()
}

/// Finds declarations across the files of a workspace.
pub(super) struct Resolver<'a> {
    files: &'a [Source<'a>],
    /// The path others import each file by: without its extension, and without `index`,
    /// `__init__` or `mod`.
    places: Vec<&'a str>,
    by_place: HashMap<&'a str, Vec<usize>>,
    by_name: HashMap<&'a str, Vec<usize>>,
    /// Rust: the folder of each file's crate, with its root file.
    roots: HashMap<&'a str, usize>,
    /// Rust: the types that have a method of a name, by file.
    owners: HashMap<&'a str, Vec<(usize, &'a str)>>,
}

/// The folder of the crate a Rust file belongs to.
fn crate_of(path: &str) -> &str {
    if path.starts_with("src/") {
        return "";
    }
    let inside = ["/src/", "/tests/", "/benches/", "/examples/"].iter();
    inside
        .filter_map(|part| path.find(part))
        .min()
        .map_or("", |at| &path[..at])
}

impl<'a> Resolver<'a> {
    pub fn new(files: &'a [Source<'a>]) -> Self {
        let mut found = Self {
            files,
            places: Vec::with_capacity(files.len()),
            by_place: HashMap::new(),
            by_name: HashMap::new(),
            roots: HashMap::new(),
            owners: HashMap::new(),
        };
        for (at, file) in files.iter().enumerate() {
            let mut place = without_extension(file.path);
            let stem = last(place);
            if matches!(stem, "index" | "__init__" | "mod") {
                place = parent(place);
            }
            if file.family == Family::Rust {
                let folder = crate_of(file.path);
                let root = matches!(stem, "lib" | "main") && last(parent(file.path)) == "src";
                // A crate with both is used through its library.
                if root && (stem == "lib" || !found.roots.contains_key(folder)) {
                    found.roots.insert(folder, at);
                }
                for symbol in file.symbols.keys() {
                    if let Some((owner, method)) = symbol.rsplit_once('.') {
                        found.owners.entry(method).or_default().push((at, owner));
                    }
                }
            }
            found.places.push(place);
            found.by_place.entry(place).or_default().push(at);
            found.by_name.entry(last(place)).or_default().push(at);
        }
        found
    }

    /// The symbols of other files that the file uses.
    pub fn used_by(&self, from: usize) -> HashSet<(usize, &'a str)> {
        let mut used = HashSet::new();
        match self.files[from].family {
            Family::Rust => self.rust_uses(from, &mut used),
            _ => self.imported(from, &mut used),
        }
        used.retain(|(file, _)| *file != from);
        used
    }

    /// The files of one family among `found` that are closest to `from`.
    fn closest(&self, from: usize, found: impl Iterator<Item = usize>) -> Vec<usize> {
        let source = &self.files[from];
        let near = |at: &usize| closeness(self.files[*at].path, source.path);
        let found: Vec<usize> = found
            .filter(|at| self.files[*at].family == source.family)
            .collect();
        let best = found.iter().map(near).max();
        found
            .into_iter()
            .filter(|at| Some(near(at)) == best)
            .collect()
    }

    fn named(&self, name: &str) -> impl Iterator<Item = usize> + '_ {
        self.by_name.get(name).into_iter().flatten().copied()
    }

    // ---- JavaScript and Python -------------------------------------------------------------

    /// The files an import means; none for a package that is not in the workspace.
    fn module(&self, from: usize, wanted: &str) -> Vec<usize> {
        let source = &self.files[from];
        let python = source.family == Family::Python;
        if wanted.starts_with('.') {
            let mut place = parent(source.path).to_string();
            let mut parts = wanted.split('/');
            if python {
                // The first dot is the file's own package.
                let up = parts.next().map_or(0, str::len).saturating_sub(1);
                for _ in 0..up {
                    place = parent(&place).to_string();
                }
            }
            for part in parts {
                match part {
                    "" | "." => {}
                    ".." => place = parent(&place).to_string(),
                    part if place.is_empty() => place = part.to_string(),
                    part => place = format!("{place}/{part}"),
                }
            }
            // `./a.js` may be `a.ts`, and `./a.logic` is a whole name.
            let known = [place.as_str(), without_extension(&place)];
            let known = known.iter().find_map(|place| self.by_place.get(place));
            return self.closest(from, known.into_iter().flatten().copied());
        }
        let wanted = without_extension(wanted);
        let mut parts = wanted.splitn(2, '/');
        let first = parts.next().unwrap_or_default();
        let (package, tail) = if python {
            (None, wanted)
        } else if matches!(first, "~" | "@" | "#" | "$") {
            (None, parts.next().unwrap_or_default())
        } else if first.starts_with('@') {
            let rest = parts.next().unwrap_or_default();
            let (name, tail) = rest.split_once('/').unwrap_or((rest, ""));
            (Some(name), tail)
        } else {
            (Some(first), parts.next().unwrap_or_default())
        };
        let inside = |at: &usize| {
            let mut folders = self.files[*at].path.split('/');
            package.map_or(true, |name| folders.any(|folder| folder == name))
        };
        if tail.is_empty() {
            let Some(package) = package else {
                return Vec::new();
            };
            let entry = format!("{package}/src");
            let entries = self
                .named("src")
                .filter(|at| ends_with_path(self.places[*at], &entry));
            return self.closest(from, entries.chain(self.named(package)));
        }
        let fits = self
            .named(last(tail))
            .filter(|at| ends_with_path(self.places[*at], tail));
        self.closest(from, fits.filter(inside))
    }

    /// Where a module gets a name from that others import from it.
    fn exported(&self, file: usize, name: &str, hops: usize) -> Vec<(usize, &'a str)> {
        if let Some((symbol, true)) = self.files[file].symbols.get_key_value(name) {
            return vec![(file, symbol)];
        }
        if hops == 0 {
            return Vec::new();
        }
        let passed = self.files[file]
            .mentions
            .imports
            .iter()
            .filter(|import| import.passes_on);
        let passed = passed.filter(|import| import.whole || import.names.iter().any(|n| n == name));
        for import in passed {
            for next in self.module(file, &import.from) {
                let found = self.exported(next, name, hops - 1);
                if !found.is_empty() {
                    return found;
                }
            }
        }
        Vec::new()
    }

    fn imported(&self, from: usize, used: &mut HashSet<(usize, &'a str)>) {
        let mentions = self.files[from].mentions;
        for import in &mentions.imports {
            for file in self.module(from, &import.from) {
                for name in &import.names {
                    used.extend(self.exported(file, name, MAX_HOPS));
                }
                if import.whole && !import.passes_on {
                    let symbols = self.files[file].symbols.iter();
                    let said = symbols
                        .filter(|(name, shared)| **shared && mentions.words.contains(**name));
                    used.extend(said.map(|(name, _)| (file, *name)));
                }
            }
        }
        let classes: Vec<_> = used.iter().copied().collect();
        for (file, class) in classes {
            for symbol in self.files[file].symbols.keys() {
                let method = symbol
                    .strip_prefix(class)
                    .and_then(|rest| rest.strip_prefix('.'));
                if method.is_some_and(|name| mentions.members.contains(name) && !is_common(name)) {
                    used.insert((file, symbol));
                }
            }
        }
    }

    // ---- Rust ------------------------------------------------------------------------------

    /// The files of the module that `path` names in the code of `from`.
    fn rust_module(&self, from: usize, path: &[String]) -> Vec<usize> {
        let own = crate_of(self.files[from].path);
        let mut home = own;
        let mut at = from;
        let mut rest = path;
        while let Some(first) = rest.first() {
            match first.as_str() {
                "self" => {}
                "super" => match self.rust_parent(at) {
                    Some(parent) => at = parent,
                    None => return Vec::new(),
                },
                "crate" => match self.roots.get(own) {
                    Some(root) => at = *root,
                    None => return Vec::new(),
                },
                _ => break,
            }
            rest = &rest[1..];
        }
        if rest.is_empty() {
            return vec![at];
        }
        if rest.len() == path.len() {
            let library = |folder: &&&str| last(folder).replace('-', "_") == rest[0];
            if let Some(folder) = self.roots.keys().find(library) {
                home = folder;
                rest = &rest[1..];
                if rest.is_empty() {
                    return vec![self.roots[home]];
                }
            }
        }
        // Every step has to be a module of the crate, so another library's do not fit.
        let tail = rest.join("/");
        let named = self.named(last(&tail)).filter(|at| {
            self.files[*at].family == Family::Rust
                && crate_of(self.files[*at].path) == home
                && ends_with_path(self.places[*at], &tail)
        });
        self.closest(at, named)
    }

    fn rust_parent(&self, at: usize) -> Option<usize> {
        let path = self.files[at].path;
        let home = crate_of(path);
        let root = *self.roots.get(home)?;
        if at == root {
            return None;
        }
        let up = parent(self.places[at]);
        let mut modules = self.by_place.get(up).into_iter().flatten().copied();
        let module = modules.find(|at| self.files[*at].family == Family::Rust);
        Some(module.unwrap_or(root))
    }

    /// Where `path`, as the code of `from` says it, is declared.
    fn declared(&self, from: usize, path: &[String], hops: usize) -> Vec<(usize, &'a str)> {
        let Some((name, module)) = path.split_last() else {
            return Vec::new();
        };
        // `Type::method`, wherever the type comes from.
        if let Some(owner) = module.last() {
            let full = format!("{owner}.{name}");
            let types = match module.len() {
                1 => self.in_scope(from, owner, hops),
                _ => self.declared(from, module, hops),
            };
            // The methods may stand apart from the type.
            for (file, _) in types {
                let home = crate_of(self.files[file].path);
                let owners = self.owners.get(name.as_str()).into_iter().flatten();
                let near =
                    owners.filter(|(at, of)| of == owner && crate_of(self.files[*at].path) == home);
                let files = std::iter::once(file).chain(near.map(|(at, _)| *at));
                for at in files {
                    if let Some((symbol, true)) =
                        self.files[at].symbols.get_key_value(full.as_str())
                    {
                        return vec![(at, symbol)];
                    }
                }
            }
        }
        for file in self.rust_module(from, module) {
            // A module sees what the ones around it keep to themselves.
            let private = module.first().is_some_and(|first| first == "super");
            match self.files[file].symbols.get_key_value(name.as_str()) {
                Some((symbol, shared)) if *shared || private => return vec![(file, symbol)],
                _ => {}
            }
            if hops > 0 {
                let found = self.brought_in(file, name, hops - 1);
                if !found.is_empty() {
                    return found;
                }
            }
        }
        Vec::new()
    }

    /// Where a file's `use` items get `name` from.
    fn brought_in(&self, file: usize, name: &str, hops: usize) -> Vec<(usize, &'a str)> {
        let uses = &self.files[file].mentions.uses;
        let by_name = uses
            .iter()
            .filter(|path| path.len() > 1 && path.last().is_some_and(|n| n == name));
        for path in by_name.clone() {
            let found = self.declared(file, path, hops);
            if !found.is_empty() {
                return found;
            }
        }
        if by_name.count() > 0 {
            return Vec::new();
        }
        for glob in uses
            .iter()
            .filter(|path| path.last().is_some_and(|n| n == "*"))
        {
            let mut path = glob.clone();
            path.pop();
            path.push(name.to_string());
            let found = self.declared(file, &path, hops);
            if !found.is_empty() {
                return found;
            }
        }
        Vec::new()
    }

    /// Where a name that stands alone in the code of `from` is declared.
    fn in_scope(&self, from: usize, name: &str, hops: usize) -> Vec<(usize, &'a str)> {
        if let Some((symbol, _)) = self.files[from].symbols.get_key_value(name) {
            return vec![(from, symbol)];
        }
        match hops {
            0 => Vec::new(),
            _ => self.brought_in(from, name, hops - 1),
        }
    }

    fn rust_uses(&self, from: usize, used: &mut HashSet<(usize, &'a str)>) {
        let mentions = self.files[from].mentions;
        for path in mentions.uses.iter().chain(&mentions.paths) {
            if path.len() > 1 && path.last().is_some_and(|name| name != "*") {
                used.extend(self.declared(from, path, MAX_HOPS));
            }
        }
        if mentions
            .uses
            .iter()
            .any(|path| path.last().is_some_and(|name| name == "*"))
        {
            for word in &mentions.words {
                used.extend(self.in_scope(from, word, MAX_HOPS));
            }
        }
        for method in mentions.members.iter().filter(|name| !is_common(name)) {
            for (file, owner) in self.owners.get(method.as_str()).into_iter().flatten() {
                let full = format!("{owner}.{method}");
                let symbol = self.files[*file].symbols.get_key_value(full.as_str());
                if let (Some((symbol, true)), true) = (symbol, mentions.words.contains(*owner)) {
                    // Another type of that name may be meant.
                    let home = crate_of(self.files[*file].path);
                    let meant = self.in_scope(from, owner, MAX_HOPS);
                    if meant
                        .iter()
                        .any(|(at, _)| crate_of(self.files[*at].path) == home)
                    {
                        used.insert((*file, symbol));
                    }
                }
            }
        }
    }
}

fn is_common(name: &str) -> bool {
    COMMON_METHODS.binary_search(&name).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str, family: Family) -> Vec<String> {
        let mut words: Vec<String> = Mentions::read(text, family).words.into_iter().collect();
        words.sort();
        words
    }

    #[test]
    fn comments_and_texts_are_no_code() {
        let js = "// one\n/* two */ a(`three ${b({ c })} four`, 'five', /six\"/g); <p>don't {d}</p> e / f / g";
        assert_eq!(
            words(js, Family::JavaScript),
            ["a", "b", "c", "d", "don", "e", "f", "g", "p", "t"]
        );
        let rust = "/* x /* y */ z */ fn a<'life>(b: char) { r#\"raw \"q\" \"#; '\\''; 'c'; \"multi\nline\" }";
        assert_eq!(words(rust, Family::Rust), ["a", "b", "char", "fn"]);
        let python = "# no\na = '''doc\n's''' + \"x\" + b";
        assert_eq!(words(python, Family::Python), ["a", "b"]);
        assert!(COMMON_METHODS.windows(2).all(|pair| pair[0] < pair[1]));
    }

    /// What `from` uses, as `path name`, when each file shares every symbol but those after `-`.
    fn used(files: &[(&str, &str, &[&str])], from: &str) -> Vec<String> {
        let family = |path: &str| match path.rsplit_once('.').unwrap().1 {
            "rs" => Family::Rust,
            "py" => Family::Python,
            _ => Family::JavaScript,
        };
        let mentions: Vec<Mentions> = files
            .iter()
            .map(|(path, text, _)| Mentions::read(text, family(path)))
            .collect();
        let sources: Vec<Source> = files
            .iter()
            .zip(&mentions)
            .map(|((path, _, symbols), mentions)| Source {
                path,
                family: family(path),
                mentions,
                symbols: symbols
                    .iter()
                    .map(|name| (name.trim_start_matches('-'), !name.starts_with('-')))
                    .collect(),
            })
            .collect();
        let at = files.iter().position(|(path, ..)| *path == from).unwrap();
        let used = Resolver::new(&sources).used_by(at);
        let mut used: Vec<String> = used
            .iter()
            .map(|(file, name)| format!("{} {name}", files[*file].0))
            .collect();
        used.sort();
        used
    }

    #[test]
    fn a_javascript_import_leads_to_the_declaration() {
        let files: &[(&str, &str, &[&str])] = &[
            (
                "apps/web/src/app.ts",
                "import { type Id, run as go } from '@org/shared';\nimport { get } from 'lodash';\n\
                 import { Box } from './box.js';\nimport * as math from '~/lib/math';\n\
                 // helper\nnew Box().fold().push(math.sum(go('other')));",
                &[],
            ),
            ("apps/web/src/box.ts", "", &["Box", "Box.fold", "Box.push", "Box.unused"]),
            ("apps/web/src/lib/math.ts", "", &["sum", "other"]),
            ("apps/api/src/lib/math.ts", "", &["sum"]),
            ("apps/web/src/get.ts", "", &["get", "helper", "run"]),
            ("packages/shared/src/index.ts", "export * from './ids';\nexport { run } from './run';", &[]),
            ("packages/shared/src/ids.ts", "", &["Id"]),
            ("packages/shared/src/run.ts", "", &["run", "-Id"]),
        ];
        assert_eq!(
            used(files, "apps/web/src/app.ts"),
            [
                "apps/web/src/box.ts Box",
                "apps/web/src/box.ts Box.fold",
                "apps/web/src/lib/math.ts sum",
                "packages/shared/src/ids.ts Id",
                "packages/shared/src/run.ts run",
            ]
        );
    }

    #[test]
    fn a_rust_path_leads_to_the_declaration() {
        let files: &[(&str, &str, &[&str])] = &[
            (
                "crates/app/src/jobs/run.rs",
                "use super::*;\nuse my_core::{store::Store, Flag};\nuse std::process::Command;\n\
                 fn f(s: Store) { s.load_all(); s.push(1); helper(); crate::paths::clean(); Command::new(\"clean\"); limit() }",
                &["-f"],
            ),
            ("crates/app/src/jobs/mod.rs", "use crate::limits::limit;", &["-helper", "unused"]),
            ("crates/app/src/lib.rs", "", &[]),
            ("crates/app/src/limits.rs", "", &["limit"]),
            ("crates/app/src/paths.rs", "", &["clean"]),
            ("crates/app/src/process.rs", "", &["Command", "Command.new"]),
            ("crates/other/src/paths.rs", "", &["clean", "limit"]),
            ("crates/my-core/src/lib.rs", "pub use flags::Flag;", &[]),
            ("crates/my-core/src/flags.rs", "", &["Flag"]),
            ("crates/my-core/src/store.rs", "", &["Store", "Store.load_all", "Store.push"]),
        ];
        assert_eq!(
            used(files, "crates/app/src/jobs/run.rs"),
            [
                "crates/app/src/jobs/mod.rs helper",
                "crates/app/src/limits.rs limit",
                "crates/app/src/paths.rs clean",
                "crates/my-core/src/flags.rs Flag",
                "crates/my-core/src/store.rs Store",
                "crates/my-core/src/store.rs Store.load_all",
            ]
        );
    }

    #[test]
    fn a_python_import_leads_to_the_declaration() {
        let files: &[(&str, &str, &[&str])] = &[
            (
                "app/jobs/run.py",
                "from ..tools.text import (clean, wrap as w)\nimport app.store\nfrom json import load\n\
                 app.store.save(1)\nclean('drop')",
                &["main"],
            ),
            ("app/tools/text.py", "", &["clean", "wrap", "drop"]),
            ("app/store.py", "", &["save", "drop"]),
            ("app/other.py", "", &["load", "save"]),
        ];
        assert_eq!(
            used(files, "app/jobs/run.py"),
            [
                "app/store.py save",
                "app/tools/text.py clean",
                "app/tools/text.py wrap"
            ]
        );
    }
}
