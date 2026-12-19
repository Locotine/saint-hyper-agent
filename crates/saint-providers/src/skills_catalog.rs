//! Unified cross-provider Agent Skills catalog.
//!
//! Port of the TypeScript server's `provider/skillsCatalog.ts` and `claudePluginSkills.ts`:
//! aggregates `{saint base}/skills` with every provider-native skills folder, project-level
//! folders in each ancestor of the workspace, and the active Claude Code plugin skill roots.
//! Provider-native copies win name conflicts for the active provider.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// One folder that is walked for `SKILL.md` files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillRoot {
    pub path: PathBuf,
    pub scope: String,
    /// Top-level `*.md` files count as skills (pi/omp profiles).
    pub include_markdown_files: bool,
    /// Prefix for plugin-provided skills whose native invocation is namespaced.
    pub namespace: Option<String>,
    /// Provider-owned plugin caches must not traverse linked content outside the install.
    pub follow_symlinks: bool,
}

impl SkillRoot {
    fn plain(path: PathBuf, scope: &str) -> Self {
        Self {
            path,
            scope: scope.to_string(),
            include_markdown_files: false,
            namespace: None,
            follow_symlinks: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrontmatterValue {
    Str(String),
    Bool(bool),
}

// ── Frontmatter parsing ──────────────────────────────────────────────

fn strip_yaml_quotes(value: &str) -> &str {
    let trimmed = value.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        return trimmed[1..trimmed.len() - 1].trim();
    }
    trimmed
}

fn parse_yaml_scalar(value: &str) -> FrontmatterValue {
    let unquoted = strip_yaml_quotes(value);
    match unquoted.to_ascii_lowercase().as_str() {
        "true" => FrontmatterValue::Bool(true),
        "false" => FrontmatterValue::Bool(false),
        _ => FrontmatterValue::Str(unquoted.to_string()),
    }
}

fn frontmatter_block(markdown: &str) -> Option<String> {
    let normalized = markdown.replace("\r\n", "\n");
    let rest = normalized.strip_prefix("---")?;
    // `^---\s*\n`: only whitespace may follow the opening fence on its line.
    let newline = rest.find('\n')?;
    if !rest[..newline].trim().is_empty() {
        return None;
    }
    let body = &rest[newline + 1..];
    // `\n---\s*(?:\n|$)`: the closing fence starts a line; only whitespace may follow it.
    let mut from = 0usize;
    while let Some(rel) = body[from..].find("\n---") {
        let pos = from + rel;
        let after = &body[pos + 4..];
        let line_end = after.find('\n').unwrap_or(after.len());
        if after[..line_end].trim().is_empty() {
            return Some(body[..pos].to_string());
        }
        from = pos + 1;
    }
    None
}

/// Reads Agent Skills frontmatter as YAML so block scalars and nested maps parse correctly.
/// Frontmatter that is not valid YAML falls back to a lenient `key: value` line reader.
pub fn parse_skill_frontmatter(markdown: &str) -> BTreeMap<String, FrontmatterValue> {
    let Some(block) = frontmatter_block(markdown) else {
        return BTreeMap::new();
    };

    if let Ok(serde_yaml::Value::Mapping(map)) = serde_yaml::from_str::<serde_yaml::Value>(&block) {
        let mut record = BTreeMap::new();
        let mut metadata_short: Option<String> = None;
        for (key, value) in &map {
            let Some(key) = key.as_str() else { continue };
            match value {
                serde_yaml::Value::String(s) => {
                    record.insert(key.to_string(), FrontmatterValue::Str(s.trim().to_string()));
                }
                serde_yaml::Value::Bool(b) => {
                    record.insert(key.to_string(), FrontmatterValue::Bool(*b));
                }
                serde_yaml::Value::Mapping(inner) if key == "metadata" => {
                    if let Some(serde_yaml::Value::String(s)) = inner.get("short-description") {
                        metadata_short = Some(s.trim().to_string());
                    }
                }
                _ => {}
            }
        }
        if let Some(short) = metadata_short {
            record
                .entry("short-description".to_string())
                .or_insert(FrontmatterValue::Str(short));
        }
        return record;
    }

    let mut record = BTreeMap::new();
    for line in block.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(sep) = trimmed.find(':') else {
            continue;
        };
        if sep == 0 {
            continue;
        }
        let key = trimmed[..sep].trim();
        let value = trimmed[sep + 1..].trim();
        if key.is_empty() || value.is_empty() {
            continue;
        }
        record.insert(key.to_string(), parse_yaml_scalar(value));
    }
    record
}

fn read_string_field(fm: &BTreeMap<String, FrontmatterValue>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| match fm.get(*key) {
        Some(FrontmatterValue::Str(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        _ => None,
    })
}

fn read_bool_field(fm: &BTreeMap<String, FrontmatterValue>, keys: &[&str]) -> Option<bool> {
    keys.iter().find_map(|key| match fm.get(*key) {
        Some(FrontmatterValue::Bool(b)) => Some(*b),
        _ => None,
    })
}

// ── Filesystem walking ───────────────────────────────────────────────

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `path.resolve` comparison key: case-insensitive on Windows.
fn path_key(path: &Path) -> String {
    let s = absolute(path).to_string_lossy().to_string();
    if cfg!(windows) {
        s.to_lowercase()
    } else {
        s
    }
}

pub fn ancestors_from_deepest(cwd: &Path) -> Vec<PathBuf> {
    absolute(cwd).ancestors().map(Path::to_path_buf).collect()
}

fn is_walkable_dir(path: &Path, file_type: std::fs::FileType, follow_symlinks: bool) -> bool {
    if file_type.is_dir() {
        return true;
    }
    if !follow_symlinks || !file_type.is_symlink() {
        return false;
    }
    std::fs::metadata(path).is_ok_and(|m| m.is_dir())
}

fn is_readable_markdown_file(path: &Path, name: &str, file_type: std::fs::FileType) -> bool {
    let lower = name.to_ascii_lowercase();
    if !lower.ends_with(".md") || lower == "skill.md" {
        return false;
    }
    if file_type.is_file() {
        return true;
    }
    file_type.is_symlink() && std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

/// Finds `SKILL.md` files up to one namespace folder deep, in sorted order.
pub fn collect_skill_markdown_paths(
    root: &Path,
    include_markdown_files: bool,
    follow_symlinks: bool,
) -> Vec<PathBuf> {
    fn visit(dir: &Path, depth: usize, include_md: bool, follow: bool, out: &mut Vec<PathBuf>) {
        let skill_path = dir.join("SKILL.md");
        let meta = if follow {
            std::fs::metadata(&skill_path)
        } else {
            std::fs::symlink_metadata(&skill_path)
        };
        if meta.is_ok_and(|m| m.is_file()) {
            out.push(skill_path);
            return;
        }
        if depth >= 2 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        let mut md_files: Vec<(String, PathBuf)> = Vec::new();
        let mut subdirs: Vec<(String, PathBuf)> = Vec::new();
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let name = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            if depth == 0 && include_md && is_readable_markdown_file(&path, &name, ft) {
                md_files.push((path.to_string_lossy().to_string(), path.clone()));
            }
            if is_walkable_dir(&path, ft, follow) {
                subdirs.push((name, path));
            }
        }
        md_files.sort_by(|a, b| a.0.cmp(&b.0));
        subdirs.sort_by(|a, b| a.0.cmp(&b.0));
        out.extend(md_files.into_iter().map(|(_, p)| p));
        for (_, sub) in subdirs {
            visit(&sub, depth + 1, include_md, follow, out);
        }
    }
    let mut out = Vec::new();
    visit(root, 0, include_markdown_files, follow_symlinks, &mut out);
    out
}

pub fn read_skill_descriptor(
    skill_path: &Path,
    scope: &str,
    namespace: Option<&str>,
) -> Option<Value> {
    let raw = std::fs::read_to_string(skill_path).ok()?;
    let fm = parse_skill_frontmatter(&raw);
    let file_name = skill_path.file_name()?.to_string_lossy().to_string();
    let fallback = if file_name.eq_ignore_ascii_case("skill.md") {
        skill_path
            .parent()
            .and_then(Path::file_name)
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default()
    } else {
        skill_path
            .file_stem()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default()
    };
    let unqualified = read_string_field(&fm, &["name"]).unwrap_or(fallback);
    let name = match namespace {
        Some(ns) if !unqualified.contains(':') => format!("{ns}:{unqualified}"),
        _ => unqualified,
    };
    if name.trim().is_empty() {
        return None;
    }
    let disabled =
        read_bool_field(&fm, &["disable-model-invocation", "disableModelInvocation"]) == Some(true);
    let mut descriptor = json!({
        "name": name,
        "path": skill_path.to_string_lossy(),
        "enabled": !disabled,
        "scope": scope,
    });
    if let Some(description) = read_string_field(&fm, &["description"]) {
        descriptor["description"] = Value::String(description);
    }
    let display_name = read_string_field(&fm, &["display-name", "displayName", "title"]);
    let short_description =
        read_string_field(&fm, &["short-description", "shortDescription", "summary"]);
    if display_name.is_some() || short_description.is_some() {
        let mut iface = serde_json::Map::new();
        if let Some(d) = display_name {
            iface.insert("displayName".into(), Value::String(d));
        }
        if let Some(s) = short_description {
            iface.insert("shortDescription".into(), Value::String(s));
        }
        descriptor["interface"] = Value::Object(iface);
    }
    Some(descriptor)
}

pub fn skill_name_key(name: &str) -> String {
    name.trim().to_lowercase()
}

fn collect_descriptors_from_roots(roots: &[SkillRoot]) -> Vec<Value> {
    roots
        .iter()
        .flat_map(|root| {
            collect_skill_markdown_paths(
                &root.path,
                root.include_markdown_files,
                root.follow_symlinks,
            )
            .into_iter()
            .filter_map(|p| read_skill_descriptor(&p, &root.scope, root.namespace.as_deref()))
            .collect::<Vec<_>>()
        })
        .collect()
}

/// Dedupes by name in root order so earlier roots keep precedence.
pub fn collect_skills_from_roots(roots: &[SkillRoot]) -> Vec<Value> {
    let mut seen = HashSet::new();
    collect_descriptors_from_roots(roots)
        .into_iter()
        .filter(|skill| seen.insert(skill_name_key(skill["name"].as_str().unwrap_or_default())))
        .collect()
}

// ── Unified cross-provider catalog ───────────────────────────────────

const HOME_ORIGIN_ORDER: [&str; 11] = [
    "saint", "codex", "claude", "cursor", "grok", "factory", "opencode", "pi", "devin", "omp",
    "agents",
];

pub struct SkillsCatalogInput<'a> {
    /// Optional workspace cwd; when present, project-level skill folders are included.
    pub cwd: Option<&'a Path>,
    pub home_dir: &'a Path,
    /// The host OS home directory, never treated as a project ancestor.
    pub host_home_dir: &'a Path,
    /// Saint base dir (usually `~/.saint`); skills live in `{base}/skills`.
    pub saint_base_dir: &'a Path,
    /// Provider whose native copies win when the same skill exists in several roots.
    pub provider: Option<&'a str>,
    /// Settings needs every origin; composer/provider pickers keep one winner by name.
    pub include_duplicate_origins: bool,
    /// Bypass the short-lived discovery cache.
    pub force_reload: bool,
    /// Provider-configured agent dir (pi/omp), overriding the default profile root.
    pub agent_dir: Option<&'a Path>,
}

pub fn saint_skills_dir(saint_base_dir: &Path) -> PathBuf {
    saint_base_dir.join("skills")
}

/// Creates the portable skills folder on first use so users have a drop-in target.
pub fn ensure_saint_skills_dir(saint_base_dir: &Path) -> PathBuf {
    let dir = saint_skills_dir(saint_base_dir);
    // Discovery still works without the folder; reads simply return nothing.
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn home_roots_for_origin(origin: &str, input: &SkillsCatalogInput<'_>) -> Vec<PathBuf> {
    let home = input.home_dir;
    match origin {
        "saint" => vec![saint_skills_dir(input.saint_base_dir)],
        "codex" => vec![home.join(".codex").join("skills")],
        "claude" => vec![home.join(".claude").join("skills")],
        "cursor" => vec![
            home.join(".cursor").join("skills-cursor"),
            home.join(".cursor").join("skills"),
        ],
        "grok" => vec![home.join(".grok").join("skills")],
        "factory" => vec![home.join(".factory").join("skills")],
        "opencode" => vec![home.join(".config").join("opencode").join("skills")],
        "pi" => vec![input
            .agent_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| home.join(".pi").join("agent"))
            .join("skills")],
        "devin" => {
            let mut roots = Vec::new();
            if cfg!(windows) {
                roots.push(
                    home.join("AppData")
                        .join("Roaming")
                        .join("devin")
                        .join("skills"),
                );
                roots.push(
                    home.join("AppData")
                        .join("Roaming")
                        .join("cognition")
                        .join("skills"),
                );
            }
            roots.push(home.join(".config").join("devin").join("skills"));
            roots.push(home.join(".config").join("cognition").join("skills"));
            roots.push(home.join(".codeium").join("windsurf").join("skills"));
            roots.push(home.join(".codeium").join("windsurf-next").join("skills"));
            roots.push(
                home.join(".codeium")
                    .join("windsurf-insiders")
                    .join("skills"),
            );
            roots.push(home.join(".devin").join("skills"));
            roots
        }
        "omp" => vec![input
            .agent_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| home.join(".omp").join("agent"))
            .join("skills")],
        "agents" => vec![home.join(".agents").join("skills")],
        _ => Vec::new(),
    }
}

fn project_root_names_for_origin(origin: &str) -> &'static [&'static str] {
    match origin {
        "saint" => &[".saint"],
        "codex" => &[".codex"],
        "claude" => &[".claude"],
        "cursor" => &[".cursor"],
        "grok" => &[".grok"],
        "factory" => &[".factory"],
        "opencode" => &[".opencode"],
        "pi" => &[".pi"],
        "devin" => &[".devin", ".cognition", ".windsurf"],
        "omp" => &[".omp"],
        "agents" => &[".agents"],
        _ => &[],
    }
}

fn preferred_origins_for_provider(provider: Option<&str>) -> &'static [&'static str] {
    match provider {
        Some("codex") => &["codex", "agents"],
        Some("claudeAgent") => &["claude"],
        Some("cursor") => &["cursor", "agents", "claude", "codex"],
        Some("antigravity") => &["agents"],
        Some("grok") => &["grok", "claude", "agents"],
        Some("droid") => &["factory", "agents", "claude", "codex"],
        Some("opencode") => &["opencode", "claude", "agents"],
        Some("pi") => &["pi", "agents"],
        Some("devin") => &["devin", "claude", "agents"],
        Some("omp") => &["omp", "agents"],
        _ => &[],
    }
}

/// Native copies first, then Saint as the portable fallback, then the remaining homes.
fn ordered_origins_for_provider(provider: Option<&str>) -> Vec<&'static str> {
    let mut ordered: Vec<&'static str> = preferred_origins_for_provider(provider).to_vec();
    if !ordered.contains(&"saint") {
        ordered.push("saint");
    }
    for origin in HOME_ORIGIN_ORDER {
        if !ordered.contains(&origin) {
            ordered.push(origin);
        }
    }
    ordered
}

pub fn skills_catalog_roots(input: &SkillsCatalogInput<'_>) -> Vec<SkillRoot> {
    let ordered = ordered_origins_for_provider(input.provider);
    let markdown_origin = |origin: &str| origin == "pi" || origin == "omp";
    let home_roots: Vec<SkillRoot> = ordered
        .iter()
        .flat_map(|origin| {
            home_roots_for_origin(origin, input)
                .into_iter()
                .map(|path| SkillRoot {
                    include_markdown_files: markdown_origin(origin),
                    ..SkillRoot::plain(path, origin)
                })
        })
        .collect();
    let home_root_keys: HashSet<String> = home_roots.iter().map(|r| path_key(&r.path)).collect();
    let host_home_key = path_key(input.host_home_dir);

    let mut project_roots = Vec::new();
    if let Some(cwd) = input.cwd.filter(|c| !c.as_os_str().is_empty()) {
        for ancestor in ancestors_from_deepest(cwd) {
            // On Windows %TEMP% lives inside %USERPROFILE%: never treat the OS home as a project.
            if path_key(&ancestor) == host_home_key {
                continue;
            }
            let mut seen_names = HashSet::new();
            for origin in &ordered {
                for root_name in project_root_names_for_origin(origin) {
                    if !seen_names.insert(*root_name) {
                        continue;
                    }
                    let root_path = ancestor.join(root_name).join("skills");
                    // A cwd under the home dir reaches the home folders; keep their true origin.
                    if home_root_keys.contains(&path_key(&root_path)) {
                        continue;
                    }
                    project_roots.push(SkillRoot {
                        include_markdown_files: markdown_origin(origin),
                        ..SkillRoot::plain(root_path, "project")
                    });
                }
            }
        }
    }
    project_roots.extend(home_roots);
    project_roots
}

// ── Claude Code plugin skill roots ───────────────────────────────────

/// Drops the Windows verbatim prefix that `canonicalize` adds.
pub fn display_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

fn canonical(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()
}

fn path_is_within(parent: &Path, child: &Path) -> bool {
    child.starts_with(parent)
}

fn scope_precedence(scope: &str) -> u8 {
    match scope {
        "managed" => 0,
        "local" => 1,
        "project" => 2,
        _ => 3,
    }
}

/// Resolves the active Claude Code plugin skill roots from `installed_plugins.json`.
/// Claude keeps old plugin versions in its cache temporarily, so only the registry's current
/// install paths count, and they must resolve inside Claude's plugin cache.
pub fn discover_claude_plugin_skill_roots(home_dir: &Path, cwd: Option<&Path>) -> Vec<SkillRoot> {
    let plugins_dir = home_dir.join(".claude").join("plugins");
    let Ok(raw) = std::fs::read_to_string(plugins_dir.join("installed_plugins.json")) else {
        return Vec::new();
    };
    let Some(cache_root) = canonical(&plugins_dir.join("cache")) else {
        return Vec::new();
    };
    let Ok(manifest) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(plugins) = manifest.get("plugins").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut ids: Vec<&String> = plugins.keys().collect();
    ids.sort();
    let canonical_cwd = cwd
        .filter(|c| !c.as_os_str().is_empty())
        .and_then(canonical);

    let mut roots = Vec::new();
    let mut seen = HashSet::new();
    let mut selected = HashSet::new();
    for raw_id in ids {
        let plugin_id = raw_id.trim();
        let Some(installs) = plugins[raw_id].as_array() else {
            continue;
        };
        let Some(at) = plugin_id.find('@').filter(|i| *i > 0) else {
            continue;
        };
        let namespace = plugin_id[..at].trim();
        if namespace.is_empty() {
            continue;
        }
        let mut parsed: Vec<(&str, PathBuf, Option<PathBuf>)> = installs
            .iter()
            .filter_map(|install| {
                let install_path = install.get("installPath")?.as_str()?.trim();
                let scope = install.get("scope")?.as_str()?;
                if install_path.is_empty()
                    || !Path::new(install_path).is_absolute()
                    || !matches!(scope, "user" | "project" | "local" | "managed")
                {
                    return None;
                }
                let project_path = install
                    .get("projectPath")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from);
                Some((scope, PathBuf::from(install_path), project_path))
            })
            .collect();
        parsed.sort_by(|a, b| {
            scope_precedence(a.0)
                .cmp(&scope_precedence(b.0))
                .then_with(|| {
                    let ka = (a.2.clone().unwrap_or_default(), a.1.clone());
                    let kb = (b.2.clone().unwrap_or_default(), b.1.clone());
                    ka.cmp(&kb)
                })
        });
        for (scope, install_path, project_path) in parsed {
            if selected.contains(plugin_id) {
                break;
            }
            let applies = match scope {
                "user" | "managed" => true,
                _ => match (&canonical_cwd, project_path.as_deref()) {
                    (Some(cwd), Some(pp)) if pp.is_absolute() => {
                        canonical(pp).is_some_and(|pp| path_is_within(&pp, cwd))
                    }
                    _ => false,
                },
            };
            if !applies {
                continue;
            }
            // One effective installation per plugin id, even if the selected path is broken.
            selected.insert(plugin_id.to_string());
            let Some(install) = canonical(&install_path) else {
                continue;
            };
            if !path_is_within(&cache_root, &install) {
                continue;
            }
            let Some(skills) = canonical(&install.join("skills")) else {
                continue;
            };
            if !path_is_within(&install, &skills) || !skills.is_dir() {
                continue;
            }
            if !seen.insert(format!("{plugin_id}\u{0}{}", install.display())) {
                continue;
            }
            roots.push(SkillRoot {
                path: display_path(skills),
                scope: "claude".to_string(),
                include_markdown_files: false,
                namespace: Some(namespace.to_string()),
                follow_symlinks: false,
            });
        }
    }
    roots
}

// ── Discovery entry point ────────────────────────────────────────────

/// Composer pickers refetch aggressively; a short TTL absorbs bursts while still picking up
/// new skill files quickly.
const CACHE_TTL: Duration = Duration::from_secs(15);
const CACHE_MAX_ENTRIES: usize = 64;

type CatalogCache = HashMap<String, (Instant, Vec<Value>)>;

static CATALOG_CACHE: Mutex<Option<CatalogCache>> = Mutex::new(None);

/// Blocking filesystem scan; call it from `spawn_blocking` in async contexts.
pub fn discover_skills_catalog(input: &SkillsCatalogInput<'_>) -> Vec<Value> {
    let key = [
        input
            .cwd
            .map(|c| c.to_string_lossy().trim().to_string())
            .unwrap_or_default(),
        input.provider.unwrap_or_default().to_string(),
        input.home_dir.to_string_lossy().to_string(),
        input.saint_base_dir.to_string_lossy().to_string(),
        input
            .agent_dir
            .map(|a| a.to_string_lossy().to_string())
            .unwrap_or_default(),
        if input.include_duplicate_origins {
            "all-origins"
        } else {
            "deduped"
        }
        .to_string(),
    ]
    .join("\u{0}");

    if !input.force_reload {
        if let Ok(guard) = CATALOG_CACHE.lock() {
            if let Some((at, skills)) = guard.as_ref().and_then(|m| m.get(&key)) {
                if at.elapsed() <= CACHE_TTL {
                    return skills.clone();
                }
            }
        }
    }

    ensure_saint_skills_dir(input.saint_base_dir);
    let mut roots = skills_catalog_roots(input);
    roots.extend(discover_claude_plugin_skill_roots(
        input.home_dir,
        input.cwd,
    ));
    let skills = if input.include_duplicate_origins {
        collect_descriptors_from_roots(&roots)
    } else {
        collect_skills_from_roots(&roots)
    };

    if let Ok(mut guard) = CATALOG_CACHE.lock() {
        let map = guard.get_or_insert_with(HashMap::new);
        map.insert(key, (Instant::now(), skills.clone()));
        if map.len() > CACHE_MAX_ENTRIES {
            map.retain(|_, (at, _)| at.elapsed() <= CACHE_TTL);
        }
    }
    skills
}

pub fn filter_disabled_skills(skills: Vec<Value>, disabled_names: &[String]) -> Vec<Value> {
    if disabled_names.is_empty() {
        return skills;
    }
    let disabled: HashSet<String> = disabled_names.iter().map(|n| skill_name_key(n)).collect();
    skills
        .into_iter()
        .filter(|s| !disabled.contains(&skill_name_key(s["name"].as_str().unwrap_or_default())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "saint-skills-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn frontmatter_parses_yaml_block_scalars_and_metadata() {
        let md = "---\nname: demo\ndescription: >-\n  folded\n  text\ndisable-model-invocation: true\nmetadata:\n  short-description: tiny\n---\nbody";
        let fm = parse_skill_frontmatter(md);
        assert_eq!(fm.get("name"), Some(&FrontmatterValue::Str("demo".into())));
        assert_eq!(
            fm.get("description"),
            Some(&FrontmatterValue::Str("folded text".into()))
        );
        assert_eq!(
            fm.get("disable-model-invocation"),
            Some(&FrontmatterValue::Bool(true))
        );
        assert_eq!(
            fm.get("short-description"),
            Some(&FrontmatterValue::Str("tiny".into()))
        );
    }

    #[test]
    fn frontmatter_falls_back_to_line_reader_for_invalid_yaml() {
        let md = "---\r\nname: \"quoted\"\r\ndescription: a: b: [unclosed\r\n---\r\n";
        let fm = parse_skill_frontmatter(md);
        assert_eq!(
            fm.get("name"),
            Some(&FrontmatterValue::Str("quoted".into()))
        );
        assert_eq!(
            fm.get("description"),
            Some(&FrontmatterValue::Str("a: b: [unclosed".into()))
        );
        assert!(parse_skill_frontmatter("no frontmatter").is_empty());
    }

    #[test]
    fn catalog_walks_ancestors_orders_origins_and_filters_disabled() {
        let root = temp_root("catalog");
        let home = root.join("home");
        let base = root.join("base");
        let repo = root.join("repo");
        let cwd = repo.join("pkg");
        std::fs::create_dir_all(&cwd).unwrap();
        write(
            &repo.join(".claude/skills/shared/SKILL.md"),
            "---\nname: shared\ndescription: project copy\n---\n",
        );
        write(
            &home.join(".claude/skills/shared/SKILL.md"),
            "---\nname: Shared\n---\n",
        );
        write(
            &home.join(".codex/skills/ns/nested/SKILL.md"),
            "---\ntitle: Nested Skill\nsummary: short\n---\n",
        );
        write(
            &home.join(".pi/agent/skills/loose.md"),
            "---\nname: loose\n---\n",
        );

        let input = SkillsCatalogInput {
            cwd: Some(&cwd),
            home_dir: &home,
            host_home_dir: &home,
            saint_base_dir: &base,
            provider: Some("claudeAgent"),
            include_duplicate_origins: false,
            force_reload: true,
            agent_dir: None,
        };
        // The temp dir may sit under a real home whose folders are project ancestors here.
        let inside = |v: Vec<Value>| -> Vec<Value> {
            v.into_iter()
                .filter(|s| Path::new(s["path"].as_str().unwrap()).starts_with(&root))
                .collect()
        };
        let skills = inside(discover_skills_catalog(&input));
        assert!(saint_skills_dir(&base).is_dir());
        let names: Vec<&str> = skills.iter().filter_map(|s| s["name"].as_str()).collect();
        assert_eq!(names, vec!["shared", "nested", "loose"]);
        assert_eq!(skills[0]["scope"], "project");
        assert_eq!(skills[0]["description"], "project copy");
        assert_eq!(skills[1]["scope"], "codex");
        assert_eq!(skills[1]["interface"]["displayName"], "Nested Skill");
        assert_eq!(skills[1]["interface"]["shortDescription"], "short");
        assert_eq!(skills[2]["scope"], "pi");

        let all = inside(discover_skills_catalog(&SkillsCatalogInput {
            provider: None,
            include_duplicate_origins: true,
            ..input
        }));
        assert_eq!(all.len(), 4);

        let filtered = filter_disabled_skills(skills, &["SHARED".to_string()]);
        assert_eq!(filtered.len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn host_home_is_never_a_project_ancestor() {
        let root = temp_root("hosthome");
        let home = root.join("home");
        let cwd = home.join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let roots = skills_catalog_roots(&SkillsCatalogInput {
            cwd: Some(&cwd),
            home_dir: &home,
            host_home_dir: &home,
            saint_base_dir: &root.join("base"),
            provider: None,
            include_duplicate_origins: false,
            force_reload: true,
            agent_dir: None,
        });
        let home_claude = home.join(".claude").join("skills");
        let matches: Vec<&SkillRoot> = roots
            .iter()
            .filter(|r| path_key(&r.path) == path_key(&home_claude))
            .collect();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].scope, "claude");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn claude_plugin_roots_use_registry_and_namespace() {
        let root = temp_root("plugins");
        let home = root.join("home");
        let install = home.join(".claude/plugins/cache/market/tool/1.0.0");
        write(
            &install.join("skills/run/SKILL.md"),
            "---\nname: run\n---\n",
        );
        let orphan = home.join(".claude/plugins/cache/market/tool/0.9.0");
        write(&orphan.join("skills/old/SKILL.md"), "---\nname: old\n---\n");
        let manifest = json!({
            "plugins": {
                "tool@market": [
                    { "installPath": install.to_string_lossy(), "scope": "user" },
                    { "installPath": orphan.to_string_lossy(), "scope": "project", "projectPath": root.join("elsewhere").to_string_lossy() }
                ],
                "outside@market": [
                    { "installPath": root.to_string_lossy(), "scope": "user" }
                ]
            }
        });
        write(
            &home.join(".claude/plugins/installed_plugins.json"),
            &manifest.to_string(),
        );
        let roots = discover_claude_plugin_skill_roots(&home, None);
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].namespace.as_deref(), Some("tool"));
        let skills = collect_skills_from_roots(&roots);
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0]["name"], "tool:run");
        assert_eq!(skills[0]["scope"], "claude");
        let _ = std::fs::remove_dir_all(&root);
    }
}
