//! Finds a provider session's native transcript file (Claude Code's
//! `projects/*/<session>.jsonl`, Codex's `sessions/**/rollout-*-<thread>.jsonl`) from the
//! resume cursor Saint keeps for a thread, so a transcript handoff can point the next
//! agent at the full history.

use std::path::{Path, PathBuf};

use serde_json::Value;

/// Codex nests rollouts as `sessions/YYYY/MM/DD/`; stop well past that.
const CODEX_SESSIONS_MAX_DEPTH: usize = 5;
const MAX_ID_LENGTH: usize = 200;

/// Home folders to search, most specific first; blanks are ignored.
#[derive(Debug, Default, Clone)]
pub struct ProviderTranscriptHomes {
    /// Claude config dirs (each holds `projects/`).
    pub claude_config_dirs: Vec<String>,
    /// Codex homes (each holds `sessions/`).
    pub codex_homes: Vec<String>,
}

fn safe_id_field(cursor: &Value, key: &str) -> Option<String> {
    let value = cursor.as_object()?.get(key)?.as_str()?;
    let valid = !value.is_empty()
        && value.len() <= MAX_ID_LENGTH
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    valid.then(|| value.to_string())
}

fn unique_dirs(dirs: impl IntoIterator<Item = Option<String>>) -> Vec<PathBuf> {
    let mut seen = Vec::<String>::new();
    for dir in dirs.into_iter().flatten() {
        let trimmed = dir.trim().to_string();
        if !trimmed.is_empty() && !seen.contains(&trimmed) {
            seen.push(trimmed);
        }
    }
    seen.into_iter().map(PathBuf::from).collect()
}

fn find_claude_transcript(config_dirs: &[PathBuf], session_id: &str) -> Option<PathBuf> {
    let file_name = format!("{session_id}.jsonl");
    for config_dir in config_dirs {
        let Ok(projects) = std::fs::read_dir(config_dir.join("projects")) else {
            continue;
        };
        for project in projects.flatten() {
            if !project.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let candidate = project.path().join(&file_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn find_codex_rollout(dir: &Path, suffix: &str, depth: usize) -> Option<PathBuf> {
    let mut entries: Vec<_> = std::fs::read_dir(dir).ok()?.flatten().collect();
    // Newest folders first: date-named folders sort by name.
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.file_name()));
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_file() && name.starts_with("rollout-") && name.ends_with(suffix) {
            return Some(entry.path());
        }
        if file_type.is_dir() && depth > 0 {
            if let Some(found) = find_codex_rollout(&entry.path(), suffix, depth - 1) {
                return Some(found);
            }
        }
    }
    None
}

/// The transcript file of a thread's provider session, or None when the provider keeps
/// none Saint can locate (or the session never started).
pub fn resolve_provider_transcript_path(
    provider: &str,
    resume_cursor: &Value,
    homes: &ProviderTranscriptHomes,
    user_home: &Path,
) -> Option<PathBuf> {
    match provider {
        "claudeAgent" => {
            let session_id = safe_id_field(resume_cursor, "resume")
                .or_else(|| safe_id_field(resume_cursor, "sessionId"))?;
            let dirs = unique_dirs(
                homes
                    .claude_config_dirs
                    .iter()
                    .cloned()
                    .map(Some)
                    .chain([
                        std::env::var("CLAUDE_CONFIG_DIR").ok(),
                        Some(user_home.join(".claude").to_string_lossy().into_owned()),
                    ]),
            );
            find_claude_transcript(&dirs, &session_id)
        }
        "codex" => {
            let thread_id = safe_id_field(resume_cursor, "threadId")?;
            let suffix = format!("-{thread_id}.jsonl");
            let dirs = unique_dirs(
                homes
                    .codex_homes
                    .iter()
                    .cloned()
                    .map(Some)
                    .chain([
                        std::env::var("CODEX_HOME").ok(),
                        Some(user_home.join(".codex").to_string_lossy().into_owned()),
                    ]),
            );
            dirs.iter()
                .find_map(|home| find_codex_rollout(&home.join("sessions"), &suffix, CODEX_SESSIONS_MAX_DEPTH))
        }
        _ => None,
    }
}

/// Provider homes configured in Saint's settings (`providers.claudeAgent.homePath`,
/// `providers.codex.homePath` and each Codex account's home and shadow home).
pub fn homes_from_settings(settings: &Value) -> ProviderTranscriptHomes {
    let providers = settings.get("providers");
    let text = |value: Option<&Value>| value.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let claude_home = text(providers.and_then(|p| p.get("claudeAgent")).and_then(|c| c.get("homePath")));
    let codex = providers.and_then(|p| p.get("codex"));
    let mut codex_homes: Vec<String> = text(codex.and_then(|c| c.get("homePath"))).into_iter().collect();
    if let Some(accounts) = codex.and_then(|c| c.get("accounts")).and_then(Value::as_array) {
        for account in accounts {
            codex_homes.extend(text(account.get("homePath")));
            codex_homes.extend(text(account.get("shadowHomePath")));
        }
    }
    ProviderTranscriptHomes {
        // An isolated Claude home keeps its config in `<home>/.claude`.
        claude_config_dirs: claude_home.map(|home| format!("{home}/.claude")).into_iter().collect(),
        codex_homes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("saint-transcripts-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn finds_claude_and_codex_transcripts() {
        let root = temp_dir();
        let claude = root.join("claude");
        std::fs::create_dir_all(claude.join("projects/-repo")).unwrap();
        std::fs::write(claude.join("projects/-repo/abc-123.jsonl"), "{}").unwrap();
        let codex = root.join("codex");
        std::fs::create_dir_all(codex.join("sessions/2026/12/18")).unwrap();
        std::fs::write(codex.join("sessions/2026/12/18/rollout-x-th_1.jsonl"), "{}").unwrap();
        let homes = ProviderTranscriptHomes {
            claude_config_dirs: vec![claude.to_string_lossy().into_owned()],
            codex_homes: vec![codex.to_string_lossy().into_owned()],
        };
        let empty_home = root.join("home");
        assert_eq!(
            resolve_provider_transcript_path("claudeAgent", &json!({"resume": "abc-123"}), &homes, &empty_home),
            Some(claude.join("projects/-repo/abc-123.jsonl"))
        );
        assert_eq!(
            resolve_provider_transcript_path("codex", &json!({"threadId": "th_1"}), &homes, &empty_home),
            Some(codex.join("sessions/2026/12/18/rollout-x-th_1.jsonl"))
        );
        assert_eq!(
            resolve_provider_transcript_path("claudeAgent", &json!({"resume": "../etc"}), &homes, &empty_home),
            None
        );
        assert_eq!(resolve_provider_transcript_path("cursor", &json!({}), &homes, &empty_home), None);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reads_homes_from_settings() {
        let homes = homes_from_settings(&json!({
            "providers": {
                "claudeAgent": { "homePath": " /h/claude " },
                "codex": { "homePath": "/h/codex", "accounts": [{ "homePath": "/h/a", "shadowHomePath": "" }] }
            }
        }));
        assert_eq!(homes.claude_config_dirs, vec!["/h/claude/.claude"]);
        assert_eq!(homes.codex_homes, vec!["/h/codex", "/h/a"]);
    }
}
