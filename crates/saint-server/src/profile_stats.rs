//! `stats.getProfileStats` as TypeScript `profileStats.ts` computes it.
//!
//! Profile numbers are lifetime numbers from Saint's own database only. Live and archived
//! thread rows feed the queries directly, and every query adds the aggregates that a purge
//! snapshotted into the `profile_stats_deleted_*` tables, so deleting a thread never
//! shrinks the profile.

use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

use regex::Regex;
use rusqlite::Connection;
use serde_json::{json, Value};

/// TypeScript `SKILL_RESULT_LIMIT`.
const SKILL_RESULT_LIMIT: usize = 12;
/// TypeScript `ProviderKind`.
const PROVIDER_KINDS: &[&str] = &[
    "codex",
    "claudeAgent",
    "cursor",
    "antigravity",
    "grok",
    "droid",
    "opencode",
    "pi",
    "devin",
    "omp",
];
/// TypeScript `BUILT_IN_COMPOSER_SLASH_COMMANDS` (`@saint/shared/composerSlashCommands`).
const BUILT_IN_COMPOSER_SLASH_COMMANDS: &[&str] = &[
    "clear",
    "compact",
    "model",
    "plan",
    "debug",
    "default",
    "review",
    "fork",
    "side",
    "status",
    "subagents",
    "computer-use",
    "fast",
    "export",
    "goal",
    "rename",
    "automation",
];

/// TypeScript `userPromptEventsQuery`: prompts the user sent (native messages no
/// automation or agent dispatched) plus the archived prompts of purged threads. The
/// thread join keeps orphan message rows of purged threads out.
pub(crate) const USER_PROMPT_EVENTS: &str = "
    SELECT m.thread_id AS thread_id, t.project_id AS project_id, m.created_at AS created_at
    FROM projection_thread_messages m
    JOIN projection_threads t ON t.thread_id = m.thread_id
    WHERE m.role = 'user'
      AND m.source = 'native'
      AND (m.dispatch_origin IS NULL OR m.dispatch_origin = 'user')
    UNION ALL
    SELECT d.thread_id, d.project_id, d.created_at
    FROM profile_stats_deleted_prompts d";

/// TypeScript `queryTurnInsights`: user turns by the provider, instance, model and
/// reasoning selected when each started, plus the turn counts of purged threads.
const TURN_INSIGHTS: &str = "
    WITH per_turn AS (
      SELECT
        CASE
          WHEN json_type(e.payload_json, '$.modelSelection') = 'object'
          THEN COALESCE(
            json_extract(e.payload_json, '$.modelSelection.provider'),
            json_extract(e.payload_json, '$.modelSelection.instanceId'),
            CASE
              WHEN t.model_selection_json IS NOT NULL AND json_valid(t.model_selection_json)
              THEN COALESCE(
                json_extract(t.model_selection_json, '$.provider'),
                json_extract(t.model_selection_json, '$.instanceId')
              )
            END,
            s.provider_name
          )
          ELSE CASE
            WHEN t.model_selection_json IS NOT NULL AND json_valid(t.model_selection_json)
            THEN COALESCE(
              json_extract(t.model_selection_json, '$.provider'),
              json_extract(t.model_selection_json, '$.instanceId')
            )
            ELSE s.provider_name
          END
        END AS provider,
        CASE
          WHEN json_type(e.payload_json, '$.modelSelection') = 'object'
          THEN COALESCE(
            json_extract(e.payload_json, '$.modelSelection.instanceId'),
            s.provider_instance_id,
            CASE
              WHEN t.model_selection_json IS NOT NULL AND json_valid(t.model_selection_json)
              THEN json_extract(t.model_selection_json, '$.instanceId')
            END,
            json_extract(e.payload_json, '$.modelSelection.provider'),
            s.provider_name
          )
          ELSE CASE
            WHEN t.model_selection_json IS NOT NULL AND json_valid(t.model_selection_json)
            THEN COALESCE(
              json_extract(t.model_selection_json, '$.instanceId'),
              s.provider_instance_id,
              json_extract(t.model_selection_json, '$.provider'),
              s.provider_name
            )
            ELSE COALESCE(s.provider_instance_id, s.provider_name)
          END
        END AS instanceId,
        CASE
          WHEN json_type(e.payload_json, '$.modelSelection') = 'object'
          THEN json_extract(e.payload_json, '$.modelSelection.model')
          ELSE CASE
            WHEN t.model_selection_json IS NOT NULL AND json_valid(t.model_selection_json)
            THEN json_extract(t.model_selection_json, '$.model')
          END
        END AS model,
        CASE
          WHEN json_type(e.payload_json, '$.modelSelection') = 'object'
          THEN CASE
            WHEN json_type(e.payload_json, '$.modelSelection.options') = 'array'
            THEN (
              SELECT json_extract(option_entry.value, '$.value')
              FROM json_each(e.payload_json, '$.modelSelection.options') AS option_entry
              WHERE json_extract(option_entry.value, '$.id') IN ('reasoningEffort', 'effort')
              ORDER BY CASE json_extract(option_entry.value, '$.id')
                WHEN 'reasoningEffort' THEN 0
                ELSE 1
              END
              LIMIT 1
            )
            ELSE COALESCE(
              json_extract(e.payload_json, '$.modelSelection.options.reasoningEffort'),
              json_extract(e.payload_json, '$.modelSelection.options.effort')
            )
          END
          ELSE CASE
            WHEN t.model_selection_json IS NOT NULL AND json_valid(t.model_selection_json)
            THEN CASE
              WHEN json_type(t.model_selection_json, '$.options') = 'array'
              THEN (
                SELECT json_extract(option_entry.value, '$.value')
                FROM json_each(t.model_selection_json, '$.options') AS option_entry
                WHERE json_extract(option_entry.value, '$.id') IN ('reasoningEffort', 'effort')
                ORDER BY CASE json_extract(option_entry.value, '$.id')
                  WHEN 'reasoningEffort' THEN 0
                  ELSE 1
                END
                LIMIT 1
              )
              ELSE COALESCE(
                json_extract(t.model_selection_json, '$.options.reasoningEffort'),
                json_extract(t.model_selection_json, '$.options.effort')
              )
            END
          END
        END AS reasoning
      FROM orchestration_events e
      JOIN projection_threads t
        ON t.thread_id = COALESCE(json_extract(e.payload_json, '$.threadId'), e.stream_id)
      LEFT JOIN projection_thread_sessions s ON s.thread_id = t.thread_id
      LEFT JOIN projection_thread_messages um
        ON um.thread_id = COALESCE(json_extract(e.payload_json, '$.threadId'), e.stream_id)
       AND um.message_id = json_extract(e.payload_json, '$.messageId')
      WHERE e.event_type = 'thread.turn-start-requested'
        AND (um.dispatch_origin IS NULL OR um.dispatch_origin = 'user')
    ),
    turn_counts AS (
      SELECT provider, instanceId, model, reasoning, COUNT(*) AS count
      FROM per_turn
      GROUP BY provider, instanceId, model, reasoning
      UNION ALL
      SELECT provider, COALESCE(provider_instance_id, provider) AS instanceId,
        model, reasoning, turn_count AS count
      FROM profile_stats_deleted_turns
    )
    SELECT provider, instanceId, model, reasoning, SUM(count) AS count
    FROM turn_counts
    GROUP BY provider, instanceId, model, reasoning
    ORDER BY count DESC, provider ASC, instanceId ASC, model ASC, reasoning ASC";

/// TypeScript `querySkillUsageMessages`.
const SKILL_USAGE_MESSAGES: &str = "
    SELECT
      m.message_id,
      CASE
        WHEN m.text GLOB '*$[A-Za-z0-9]*'
          OR m.text GLOB '*/[A-Za-z0-9]*'
        THEN m.text
        ELSE NULL
      END AS text,
      m.skills_json,
      m.mentions_json
    FROM projection_thread_messages m
    JOIN projection_threads t ON t.thread_id = m.thread_id
    WHERE m.role = 'user'
      AND m.source = 'native'
      AND (m.dispatch_origin IS NULL OR m.dispatch_origin = 'user')
      AND (
        (m.skills_json IS NOT NULL AND TRIM(m.skills_json) NOT IN ('', '[]'))
        OR (m.mentions_json IS NOT NULL AND TRIM(m.mentions_json) NOT IN ('', '[]'))
        OR m.text GLOB '*$[A-Za-z0-9]*'
        OR m.text GLOB '*/[A-Za-z0-9]*'
      )
    ORDER BY m.created_at ASC, m.message_id ASC";

/// The text-only scan TypeScript falls back to on a legacy database without the
/// reference columns.
const LEGACY_SKILL_USAGE_MESSAGES: &str = "
    SELECT m.message_id, m.text, NULL, NULL
    FROM projection_thread_messages m
    JOIN projection_threads t ON t.thread_id = m.thread_id
    WHERE m.role = 'user'
      AND (
        m.text GLOB '*$[A-Za-z0-9]*'
        OR m.text GLOB '*/[A-Za-z0-9]*'
      )
    ORDER BY m.created_at ASC, m.message_id ASC";

/// One user message's skill and agent references.
pub(crate) struct SkillMessageRow {
    pub text: Option<String>,
    pub skills_json: Option<String>,
    pub mentions_json: Option<String>,
}

/// One aggregated skill or agent usage (TypeScript `SkillUsage`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SkillUsage {
    pub name: String,
    pub kind: &'static str,
    pub run_count: i64,
}

/// TypeScript `TurnInsightRow`.
pub(crate) struct TurnInsightRow {
    pub provider: Option<String>,
    pub instance_id: Option<String>,
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub count: i64,
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|v| !v.is_empty())
}

/// TypeScript `sqliteModifierFromUtcOffsetMinutes`.
pub(crate) fn tz_modifier(offset_minutes: i64) -> String {
    let sign = if offset_minutes < 0 { '-' } else { '+' };
    let abs = offset_minutes.unsigned_abs();
    format!("{sign}{:02}:{:02}", abs / 60, abs % 60)
}

/// TypeScript `inferLegacyProviderKindFromInstanceId`.
fn infer_provider_from_instance(instance_id: &str) -> Option<&'static str> {
    if let Some(kind) = PROVIDER_KINDS.iter().find(|k| **k == instance_id) {
        return Some(kind);
    }
    let lower = instance_id.to_lowercase();
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| lower.starts_with(p));
    Some(if starts(&["claude"]) {
        "claudeAgent"
    } else if starts(&["codex"]) {
        "codex"
    } else if starts(&["cursor"]) {
        "cursor"
    } else if starts(&["antigravity", "gemini", "agy"]) {
        "antigravity"
    } else if starts(&["grok"]) {
        "grok"
    } else if starts(&["droid"]) {
        "droid"
    } else if starts(&["opencode", "open_code", "kilo"]) {
        "opencode"
    } else if starts(&["omp"]) {
        "omp"
    } else if starts(&["pi"]) {
        "pi"
    } else if starts(&["devin"]) {
        "devin"
    } else {
        return None;
    })
}

/// TypeScript `inferLegacyProviderKindFromModel`.
fn infer_provider_from_model(model: &str) -> &'static str {
    let lower = model.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| lower.contains(n));
    if has(&["claude", "sonnet", "opus", "haiku"]) {
        "claudeAgent"
    } else if has(&["gemini", "antigravity"]) {
        "antigravity"
    } else if has(&["grok"]) {
        "grok"
    } else if has(&["droid"]) {
        "droid"
    } else if has(&["devin"]) {
        "devin"
    } else if has(&["opencode", "open_code", "kilo"]) {
        "opencode"
    } else if has(&["cursor"]) {
        "cursor"
    } else if lower.starts_with("pi/") || lower.contains("/pi/") {
        "pi"
    } else {
        "codex"
    }
}

/// TypeScript `normalizeProviderKind`: a known kind, else one inferred from a legacy
/// instance id or the model, else `unknown`.
pub(crate) fn normalize_provider_kind(value: Option<&str>, model: Option<&str>) -> &'static str {
    if let Some(provider) = non_empty(value) {
        if let Some(kind) = infer_provider_from_instance(provider) {
            return kind;
        }
    }
    non_empty(model).map_or("unknown", infer_provider_from_model)
}

/// TypeScript `normalizeProviderInstanceId`: a valid provider slug, else `unknown`.
fn normalize_provider_instance_id(value: Option<&str>) -> String {
    let valid = non_empty(value).filter(|id| {
        id.chars().count() <= 64
            && id.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    });
    valid.unwrap_or("unknown").to_string()
}

/// TypeScript `percent1`.
fn percent1(part: i64, total: i64) -> f64 {
    if total > 0 {
        ((part as f64 / total as f64) * 1000.0).round() / 10.0
    } else {
        0.0
    }
}

/// TypeScript `normalizeUsageName`: trimmed, without leading `$`, `/` or `@`.
fn normalize_usage_name(value: Option<&str>) -> Option<String> {
    let name = non_empty(value)?;
    let stripped = name.trim_start_matches(['$', '/', '@']).trim();
    (!stripped.is_empty()).then(|| stripped.to_string())
}

/// TypeScript `parseReferenceNames`: the `name` of each entry of a JSON array.
fn parse_reference_names(json: Option<&str>) -> Vec<String> {
    let Some(raw) = non_empty(json) else {
        return Vec::new();
    };
    let Ok(Value::Array(entries)) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| normalize_usage_name(entry.get("name").and_then(Value::as_str)))
        .collect()
}

/// TypeScript `stripProfileTrailingPromptBlocks`: drops pasted text, file comments,
/// terminal context and assistant selections appended to the end of a prompt.
fn strip_trailing_prompt_blocks(prompt: &str) -> String {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    static TRAILING_NEWLINES: OnceLock<Regex> = OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| {
        [
            "pasted_text",
            "file_comments",
            "terminal_context",
            "assistant_selection",
        ]
        .iter()
        .map(|tag| Regex::new(&format!(r"(?s)\n*<{tag}>\n.*?\n</{tag}>\s*$")).unwrap())
        .collect()
    });
    let trailing = TRAILING_NEWLINES.get_or_init(|| Regex::new(r"\n+$").unwrap());
    let mut visible = prompt.to_string();
    'strip: loop {
        for pattern in patterns {
            let replaced = pattern.replace(&visible, "");
            let next = trailing.replace(&replaced, "").into_owned();
            if next != visible {
                visible = next;
                continue 'strip;
            }
        }
        return visible;
    }
}

/// Whether `name` matches TypeScript `PROFILE_SKILL_NAME_TOKEN`: alphanumeric segments
/// joined by `:`, each allowing inner `_` and `-`.
fn is_skill_name_token(name: &str) -> bool {
    !name.is_empty()
        && name.split(':').all(|segment| {
            let bytes = segment.as_bytes();
            !bytes.is_empty()
                && bytes[0].is_ascii_alphanumeric()
                && bytes[bytes.len() - 1].is_ascii_alphanumeric()
                && bytes
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
        })
}

fn is_js_whitespace(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

/// TypeScript `extractTextSkillNames`: `$name` and `/name` tokens the user typed.
///
/// TypeScript matches them with a lookahead regex. A name ends where the run of name
/// characters ends, so a token is the whole run after the prefix when that run is a
/// valid name and is followed by the end of the text or a terminator.
fn extract_text_skill_names(text: Option<&str>) -> Vec<String> {
    let Some(prompt) = non_empty(text) else {
        return Vec::new();
    };
    let visible = strip_trailing_prompt_blocks(prompt);
    if visible.trim().is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = visible.chars().collect();
    let is_name_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':');
    let is_terminator = |c: char| is_js_whitespace(c) || ".,!?;)]}>".contains(c);
    let mut names = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let prefix = chars[i];
        if prefix != '$' && prefix != '/' {
            i += 1;
            continue;
        }
        let boundary = if i == 0 { None } else { Some(chars[i - 1]) };
        if boundary.is_some_and(|b| !(is_js_whitespace(b) || "([{<".contains(b))) {
            i += 1;
            continue;
        }
        let start = i + 1;
        let mut end = start;
        while end < chars.len() && is_name_char(chars[end]) {
            end += 1;
        }
        let raw: String = chars[start..end].iter().collect();
        let terminated = end == chars.len() || is_terminator(chars[end]);
        if !terminated || !is_skill_name_token(&raw) {
            i += 1;
            continue;
        }
        i = end;
        // Serialized prompt blocks end with tags like </pasted_text>.
        if boundary == Some('<') && prefix == '/' {
            continue;
        }
        if prefix == '/'
            && BUILT_IN_COMPOSER_SLASH_COMMANDS
                .contains(&raw.trim_start_matches('/').to_lowercase().as_str())
        {
            continue;
        }
        let explicit = raw.to_lowercase().starts_with("skill:");
        let unprefixed = if explicit {
            &raw["skill:".len()..]
        } else {
            raw.as_str()
        };
        let Some(name) = normalize_usage_name(Some(unprefixed)) else {
            continue;
        };
        // `$...` also appears in shell snippets and prices.
        let obvious_non_skill = name.starts_with(|c: char| c.is_ascii_digit())
            || (name.starts_with(|c: char| c.is_ascii_uppercase() || c == '_')
                && name
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'));
        if prefix == '$' && !explicit && obvious_non_skill {
            continue;
        }
        names.push(name);
    }
    names
}

/// TypeScript `aggregateProfileSkillUsageRows`: structured references stay authoritative,
/// text tokens backfill older rows, and purged threads add their snapshotted counts.
pub(crate) fn aggregate_skill_usage(
    rows: &[SkillMessageRow],
    archived: &[(Option<String>, Option<String>, i64)],
) -> Vec<SkillUsage> {
    // Keyed by kind and lower-cased name; insertion order is irrelevant after sorting.
    let mut counts: HashMap<(&'static str, String), SkillUsage> = HashMap::new();
    let mut add = |kind: &'static str, name: &str, by: i64| {
        counts
            .entry((kind, name.to_lowercase()))
            .and_modify(|usage| usage.run_count += by)
            .or_insert_with(|| SkillUsage {
                name: name.to_string(),
                kind,
                run_count: by,
            });
    };
    for row in rows {
        // Per message: (name, structured count, text count) by lower-cased name.
        let mut skills: Vec<(String, i64, i64)> = Vec::new();
        let mut bump = |name: String, structured: bool| {
            let key = name.to_lowercase();
            let slot = match skills.iter().position(|(n, _, _)| n.to_lowercase() == key) {
                Some(index) => &mut skills[index],
                None => {
                    skills.push((name, 0, 0));
                    skills.last_mut().unwrap()
                }
            };
            if structured {
                slot.1 += 1;
            } else {
                slot.2 += 1;
            }
        };
        for name in parse_reference_names(row.skills_json.as_deref()) {
            bump(name, true);
        }
        for name in extract_text_skill_names(row.text.as_deref()) {
            bump(name, false);
        }
        let mut agents: Vec<String> = Vec::new();
        for name in parse_reference_names(row.mentions_json.as_deref()) {
            if !agents
                .iter()
                .any(|a| a.to_lowercase() == name.to_lowercase())
            {
                agents.push(name);
            }
        }
        for (name, structured, text) in skills {
            // A selected skill can appear as a reference and as visible text: count the
            // repeated tokens without double-counting the echo.
            let increment = structured.max(text);
            if increment > 0 {
                add("skill", &name, increment);
            }
        }
        for name in agents {
            add("agent", &name, 1);
        }
    }
    for (name, kind, run_count) in archived {
        let Some(name) = normalize_usage_name(name.as_deref()) else {
            continue;
        };
        let kind = match kind.as_deref() {
            Some("skill") => "skill",
            Some("agent") => "agent",
            _ => continue,
        };
        if *run_count > 0 {
            add(kind, &name, *run_count);
        }
    }
    let mut usages: Vec<SkillUsage> = counts.into_values().collect();
    usages.sort_by(|a, b| {
        b.run_count
            .cmp(&a.run_count)
            .then_with(|| (a.kind != "skill").cmp(&(b.kind != "skill")))
            .then_with(|| locale_compare(&a.name, &b.name))
    });
    usages
}

/// An approximation of JavaScript `localeCompare` for ASCII names: case-insensitive first,
/// lower case before upper case on a tie.
fn locale_compare(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| b.cmp(a))
}

fn compare_nullable(a: Option<&str>, b: Option<&str>) -> std::cmp::Ordering {
    locale_compare(a.unwrap_or_default(), b.unwrap_or_default())
}

fn is_missing_column(error: &rusqlite::Error) -> bool {
    error.to_string().to_lowercase().contains("no such column")
}

/// TypeScript `legacyCompatibleQuery`: a legacy database missing a newer column yields
/// no rows; any other failure is an error.
fn legacy_compatible<T>(
    operation: &str,
    result: rusqlite::Result<Vec<T>>,
) -> Result<Vec<T>, String> {
    match result {
        Ok(rows) => Ok(rows),
        Err(error) if is_missing_column(&error) => {
            tracing::warn!(%operation, %error, "profile stats query skipped due to missing legacy column");
            Ok(Vec::new())
        }
        Err(error) => Err(error.to_string()),
    }
}

fn query_rows<T>(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
    map: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    conn.prepare(sql)?.query_map(params, map)?.collect()
}

/// TypeScript `queryTurnInsights`.
pub(crate) fn turn_insights(conn: &Connection) -> Result<Vec<TurnInsightRow>, String> {
    legacy_compatible(
        "profileStats.turnInsights",
        query_rows(conn, TURN_INSIGHTS, [], |r| {
            Ok(TurnInsightRow {
                provider: r.get(0)?,
                instance_id: r.get(1)?,
                model: r.get(2)?,
                reasoning: r.get(3)?,
                count: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
            })
        }),
    )
}

/// TypeScript `querySkillUsageMessages`, with its text-only legacy fallback.
fn skill_usage_messages(conn: &Connection) -> Result<Vec<SkillMessageRow>, String> {
    let map = |r: &rusqlite::Row<'_>| {
        Ok(SkillMessageRow {
            text: r.get(1)?,
            skills_json: r.get(2)?,
            mentions_json: r.get(3)?,
        })
    };
    match query_rows(conn, SKILL_USAGE_MESSAGES, [], map) {
        Ok(rows) => Ok(rows),
        Err(error) if is_missing_column(&error) => {
            tracing::warn!(%error, "profile stats skill usage fell back to text-only legacy scan");
            query_rows(conn, LEGACY_SKILL_USAGE_MESSAGES, [], map).map_err(|e| e.to_string())
        }
        Err(error) => Err(error.to_string()),
    }
}

/// The database part of TypeScript `getProfileStats`.
pub(crate) fn profile_stats(
    conn: &Connection,
    utc_offset_minutes: i64,
    today: chrono::NaiveDate,
) -> Result<Value, String> {
    let tz = tz_modifier(utc_offset_minutes);

    // Activity: one day-hour grouping gives day totals, hour totals and the lifetime count.
    let prompt_rows = legacy_compatible(
        "profileStats.promptActivity",
        query_rows(
            conn,
            &format!(
                "WITH prompt_events AS ({USER_PROMPT_EVENTS})
                 SELECT
                   STRFTIME('%Y-%m-%d', DATETIME(created_at, ?1)) AS day,
                   CAST(STRFTIME('%H', DATETIME(created_at, ?1)) AS INTEGER) AS hour,
                   COUNT(*) AS count
                 FROM prompt_events
                 GROUP BY day, hour
                 ORDER BY day ASC, hour ASC"
            ),
            [&tz],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        ),
    )?;
    let total_threads = legacy_compatible(
        "profileStats.totalThreads",
        query_rows(
            conn,
            "SELECT (SELECT COUNT(*) FROM projection_threads)
               + (SELECT COUNT(*) FROM profile_stats_deleted_threads)",
            [],
            |r| r.get::<_, i64>(0),
        ),
    )?
    .first()
    .copied()
    .unwrap_or(0);
    let turn_rows = turn_insights(conn)?;
    let skill_rows = skill_usage_messages(conn)?;
    let archived_skills = legacy_compatible(
        "profileStats.archivedSkillUsage",
        query_rows(
            conn,
            "SELECT name, kind, run_count FROM profile_stats_deleted_skills",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                ))
            },
        ),
    )?;
    let most_worked = legacy_compatible(
        "profileStats.mostWorkedProject",
        query_rows(
            conn,
            &format!(
                "WITH project_prompts AS ({USER_PROMPT_EVENTS})
                 SELECT
                   p.project_id, p.title, p.workspace_root,
                   COUNT(*) AS promptCount,
                   COUNT(DISTINCT e.thread_id) AS threadCount,
                   COUNT(DISTINCT STRFTIME('%Y-%m-%d', DATETIME(e.created_at, ?1))) AS activeDays,
                   MAX(e.created_at) AS lastWorkedAt
                 FROM project_prompts e
                 JOIN projection_projects p ON p.project_id = e.project_id
                 WHERE p.kind = 'project'
                 GROUP BY p.project_id, p.title, p.workspace_root
                 ORDER BY promptCount DESC, activeDays DESC, lastWorkedAt DESC, p.title ASC
                 LIMIT 1"
            ),
            [&tz],
            |r| {
                let text = |i: usize| -> rusqlite::Result<Option<String>> {
                    Ok(r.get::<_, Option<String>>(i)?
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty()))
                };
                Ok((
                    text(0)?,
                    text(1)?,
                    text(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    text(6)?,
                ))
            },
        ),
    )?;

    let mut count_by_day: BTreeMap<chrono::NaiveDate, u64> = BTreeMap::new();
    let mut hour_counts = [0i64; 24];
    let mut total_prompts = 0i64;
    for (day, hour, count) in &prompt_rows {
        if let Some(day) = non_empty(day.as_deref())
            .and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
        {
            *count_by_day.entry(day).or_default() += *count as u64;
        }
        hour_counts[hour.unwrap_or(0).rem_euclid(24) as usize] += count;
        total_prompts += count;
    }
    let heatmap = crate::rpc::server_and_provider::build_heatmap(&count_by_day, today);
    let (current_streak, longest_streak) = streaks(&count_by_day, today);

    let mut best_hour: Option<usize> = None;
    let mut best_hour_count = 0i64;
    for (hour, &count) in hour_counts.iter().enumerate() {
        if count > best_hour_count {
            best_hour_count = count;
            best_hour = Some(hour);
        }
    }
    let active_hours = match best_hour {
        Some(hour) => json!({
            "startHour": hour,
            "endHour": null,
            "turnCount": best_hour_count,
            "label": crate::rpc::server_and_provider::peak_hour_label(hour),
        }),
        None => json!({ "startHour": null, "endHour": null, "turnCount": 0, "label": null }),
    };

    // Provider and model mix, by turn.
    struct ModelCount {
        provider: Option<String>,
        instance_id: Option<String>,
        model: Option<String>,
        count: i64,
    }
    let mut model_counts: Vec<ModelCount> = Vec::new();
    let mut reasoning_counts: Vec<(String, i64)> = Vec::new();
    for row in &turn_rows {
        let raw_provider = non_empty(row.provider.as_deref());
        let kind = normalize_provider_kind(raw_provider, row.model.as_deref());
        let provider = if kind == "unknown" {
            raw_provider.map(str::to_string)
        } else {
            Some(kind.to_string())
        };
        let instance_id = non_empty(row.instance_id.as_deref())
            .or(raw_provider)
            .map(str::to_string)
            .or_else(|| (kind != "unknown").then(|| kind.to_string()));
        let model = non_empty(row.model.as_deref()).map(str::to_string);
        match model_counts
            .iter_mut()
            .find(|m| m.provider == provider && m.instance_id == instance_id && m.model == model)
        {
            Some(existing) => existing.count += row.count,
            None => model_counts.push(ModelCount {
                provider,
                instance_id,
                model,
                count: row.count,
            }),
        }
        if let Some(reasoning) = non_empty(row.reasoning.as_deref()) {
            match reasoning_counts.iter_mut().find(|(r, _)| r == reasoning) {
                Some(existing) => existing.1 += row.count,
                None => reasoning_counts.push((reasoning.to_string(), row.count)),
            }
        }
    }
    model_counts.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| compare_nullable(a.provider.as_deref(), b.provider.as_deref()))
            .then_with(|| compare_nullable(a.instance_id.as_deref(), b.instance_id.as_deref()))
            .then_with(|| compare_nullable(a.model.as_deref(), b.model.as_deref()))
    });
    let total_model_turns: i64 = model_counts.iter().map(|m| m.count).sum();
    let provider_models: Vec<Value> = model_counts
        .iter()
        .take(8)
        .map(|m| {
            json!({
                "provider": normalize_provider_kind(m.provider.as_deref(), m.model.as_deref()),
                "instanceId": normalize_provider_instance_id(m.instance_id.as_deref()),
                "model": non_empty(m.model.as_deref()).unwrap_or("unknown"),
                "turnCount": m.count,
                "percent": percent1(m.count, total_model_turns),
            })
        })
        .collect();
    // Turn-based ranking, in first-seen order like a JavaScript Map.
    let mut provider_turns: Vec<(&'static str, i64)> = Vec::new();
    for m in &model_counts {
        let kind = normalize_provider_kind(m.provider.as_deref(), m.model.as_deref());
        if kind == "unknown" {
            continue;
        }
        match provider_turns.iter_mut().find(|(k, _)| *k == kind) {
            Some(existing) => existing.1 += m.count,
            None => provider_turns.push((kind, m.count)),
        }
    }
    let total_known_turns: i64 = provider_turns.iter().map(|(_, c)| c).sum();
    let mut top_provider: Option<(&str, i64)> = None;
    for &(kind, count) in &provider_turns {
        if count > top_provider.map_or(0, |(_, c)| c) {
            top_provider = Some((kind, count));
        }
    }
    reasoning_counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| locale_compare(&a.0, &b.0)));
    let total_reasoned: i64 = reasoning_counts.iter().map(|(_, c)| c).sum();
    let top_reasoning = reasoning_counts.first();

    let all_skills = aggregate_skill_usage(&skill_rows, &archived_skills);
    let total_skills_used: i64 = all_skills.iter().map(|s| s.run_count).sum();
    let skills: Vec<Value> = all_skills
        .iter()
        .take(SKILL_RESULT_LIMIT)
        .map(|s| {
            json!({
                "name": s.name,
                "displayName": format!("{}{}", if s.kind == "skill" { "$" } else { "@" }, s.name),
                "kind": s.kind,
                "runCount": s.run_count,
            })
        })
        .collect();

    let most_worked_project = most_worked
        .into_iter()
        .next()
        .and_then(
            |(project_id, title, workspace_root, prompts, threads, days, last_worked_at)| {
                Some(json!({
                    "projectId": project_id?,
                    "title": title?,
                    "workspaceRoot": workspace_root?,
                    "promptCount": prompts,
                    "threadCount": threads,
                    "activeDays": days,
                    "lastWorkedAt": last_worked_at?,
                }))
            },
        )
        .unwrap_or(Value::Null);

    Ok(json!({
        "activity": {
            "currentStreakDays": current_streak,
            "longestStreakDays": longest_streak,
            "totalPromptsSent": total_prompts,
            "totalThreads": total_threads,
            "promptsToday": count_by_day.get(&today).copied().unwrap_or(0),
            "heatmapMetric": "prompts",
            "heatmap": heatmap,
        },
        "activeHours": active_hours,
        "insights": {
            "topProvider": top_provider.map(|(k, _)| k),
            "topProviderPercent": top_provider
                .filter(|_| total_known_turns > 0)
                .map(|(_, c)| percent1(c, total_known_turns)),
            "topReasoning": top_reasoning.map(|(r, _)| r),
            "topReasoningPercent": top_reasoning
                .filter(|_| total_reasoned > 0)
                .map(|(_, c)| percent1(*c, total_reasoned)),
            "skillsExplored": all_skills.len(),
            "totalSkillsUsed": total_skills_used,
        },
        "providerModels": provider_models,
        "mostUsedSkill": skills.first().cloned().unwrap_or(Value::Null),
        "skills": skills,
        "mostWorkedProject": most_worked_project,
        "quota": {
            "status": "unavailable",
            "provider": null,
            "window": null,
            "usedPercent": null,
            "resetsAt": null,
            "planName": null,
        },
    }))
}

/// TypeScript `computeStreaks`: the longest run of active days, and the current run,
/// which stays alive through today when yesterday was active.
fn streaks(
    count_by_day: &BTreeMap<chrono::NaiveDate, u64>,
    today: chrono::NaiveDate,
) -> (u64, u64) {
    let active: Vec<chrono::NaiveDate> = count_by_day
        .iter()
        .filter(|(_, &count)| count > 0)
        .map(|(&day, _)| day)
        .collect();
    let mut longest = 0;
    let mut run = 0;
    let mut previous: Option<chrono::NaiveDate> = None;
    for &day in &active {
        run = if previous.and_then(|p| p.succ_opt()) == Some(day) {
            run + 1
        } else {
            1
        };
        longest = longest.max(run);
        previous = Some(day);
    }
    let is_active = |day: chrono::NaiveDate| count_by_day.get(&day).is_some_and(|&c| c > 0);
    let yesterday = today.pred_opt();
    let mut anchor = if is_active(today) {
        Some(today)
    } else {
        yesterday.filter(|&d| is_active(d))
    };
    let mut current = 0;
    while let Some(day) = anchor.filter(|&d| is_active(d)) {
        current += 1;
        anchor = day.pred_opt();
    }
    (current, longest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(
        text: Option<&str>,
        skills: Option<&str>,
        mentions: Option<&str>,
    ) -> SkillMessageRow {
        SkillMessageRow {
            text: text.map(str::to_string),
            skills_json: skills.map(str::to_string),
            mentions_json: mentions.map(str::to_string),
        }
    }

    #[test]
    fn text_skill_tokens_follow_the_typescript_rules() {
        assert_eq!(
            extract_text_skill_names(Some(
                "run $deploy then /review and /lint, $skill:PDF $5 $HOME a$b"
            )),
            vec!["deploy", "lint", "PDF"]
        );
        assert_eq!(
            extract_text_skill_names(Some(
                "$a $b (/c) $d-e- /x:y\n<pasted_text>\n/hidden\n</pasted_text>"
            )),
            vec!["a", "b", "c", "x:y"]
        );
    }

    #[test]
    fn skill_usage_counts_references_text_and_archived_rows() {
        let rows = vec![
            message(
                Some("use $deploy and $deploy"),
                Some(r#"[{"name":"deploy"}]"#),
                None,
            ),
            message(
                None,
                Some(r#"[{"name":"$Review"}]"#),
                Some(r#"[{"name":"@helper"},{"name":"Helper"}]"#),
            ),
        ];
        let archived = vec![
            (Some("review".to_string()), Some("skill".to_string()), 3),
            (Some("x".to_string()), Some("other".to_string()), 9),
        ];
        let usages = aggregate_skill_usage(&rows, &archived);
        let summary: Vec<(String, &str, i64)> = usages
            .into_iter()
            .map(|u| (u.name, u.kind, u.run_count))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("Review".to_string(), "skill", 4),
                ("deploy".to_string(), "skill", 2),
                ("helper".to_string(), "agent", 1),
            ]
        );
    }

    #[test]
    fn providers_normalize_like_typescript() {
        assert_eq!(
            normalize_provider_kind(Some("claude-work"), None),
            "claudeAgent"
        );
        assert_eq!(
            normalize_provider_kind(Some("mystery"), Some("gpt-5")),
            "codex"
        );
        assert_eq!(normalize_provider_kind(None, None), "unknown");
        assert_eq!(normalize_provider_instance_id(Some("9bad")), "unknown");
        assert_eq!(tz_modifier(-330), "-05:30");
    }

    #[test]
    fn profile_stats_merge_live_rows_with_purged_snapshots() {
        let (state, tmp) = crate::rpc::server_and_provider::tests::isolated_state();
        let db = state.db.as_ref().unwrap().lock().unwrap();
        let at = "2026-12-20T10:00:00.000Z";
        db.upsert_thread(
            "t-1",
            "p-1",
            "t",
            r#"{"provider":"codex","model":"gpt-5"}"#,
            "full-access",
            "default",
            None,
            None,
            "local",
            at,
            at,
        )
        .unwrap();
        let conn = db.connection();
        conn.execute_batch(
            r#"
            INSERT INTO projection_projects (project_id, kind, title, workspace_root,
              scripts_json, created_at, updated_at)
              VALUES ('p-1', 'project', 'Repo', '/repo', '[]', '2026-12-01T00:00:00.000Z',
                '2026-12-01T00:00:00.000Z');
            INSERT INTO projection_thread_messages (message_id, thread_id, role, text,
              is_streaming, created_at, updated_at, skills_json)
              VALUES
              ('m-1', 't-1', 'user', 'please $deploy', 0, '2026-12-20T10:00:00.000Z',
                '2026-12-20T10:00:00.000Z', NULL),
              ('m-2', 't-1', 'user', 'again', 0, '2026-12-21T10:00:00.000Z',
                '2026-12-21T10:00:00.000Z', '[{"name":"review"}]'),
              ('m-3', 't-1', 'assistant', '$ignored', 0, '2026-12-21T10:00:01.000Z',
                '2026-12-21T10:00:01.000Z', NULL);
            INSERT INTO orchestration_events (event_id, aggregate_kind, stream_id,
              stream_version, event_type, occurred_at, actor_kind, payload_json, metadata_json)
              VALUES
              ('e-1', 'thread', 't-1', 1, 'thread.turn-start-requested',
                '2026-12-20T10:00:00.000Z', 'client',
                '{"threadId":"t-1","messageId":"m-1","modelSelection":{"provider":"claudeAgent","model":"opus","options":[{"id":"effort","value":"high"}]}}',
                '{}'),
              ('e-2', 'thread', 't-1', 2, 'thread.turn-start-requested',
                '2026-12-21T10:00:00.000Z', 'client', '{"threadId":"t-1","messageId":"m-2"}', '{}');
            INSERT INTO profile_stats_deleted_threads VALUES ('gone', 'p-1', '2026-12-19T00:00:00.000Z');
            INSERT INTO profile_stats_deleted_prompts VALUES
              ('gone', 'p-1', '2026-12-19T09:00:00.000Z');
            INSERT INTO profile_stats_deleted_turns (thread_id, provider, model, reasoning, turn_count)
              VALUES ('gone', 'claudeAgent', 'opus', 'high', 2);
            INSERT INTO profile_stats_deleted_skills VALUES ('gone', 'deploy', 'skill', 4);
            "#,
        )
        .unwrap();
        let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
        let stats = profile_stats(conn, 0, today).unwrap();
        assert_eq!(stats["activity"]["totalPromptsSent"], 3);
        assert_eq!(stats["activity"]["totalThreads"], 2);
        assert_eq!(stats["activity"]["promptsToday"], 1);
        assert_eq!(stats["activity"]["currentStreakDays"], 3);
        assert_eq!(stats["activeHours"]["startHour"], 10);
        assert_eq!(stats["insights"]["topProvider"], "claudeAgent");
        assert_eq!(stats["insights"]["topProviderPercent"], 75.0);
        assert_eq!(stats["insights"]["topReasoning"], "high");
        assert_eq!(stats["providerModels"][0]["model"], "opus");
        assert_eq!(stats["providerModels"][0]["turnCount"], 3);
        assert_eq!(stats["providerModels"][1]["provider"], "codex");
        assert_eq!(stats["mostUsedSkill"]["displayName"], "$deploy");
        assert_eq!(stats["mostUsedSkill"]["runCount"], 5);
        assert_eq!(stats["insights"]["totalSkillsUsed"], 6);
        assert_eq!(stats["mostWorkedProject"]["promptCount"], 3);
        assert_eq!(stats["mostWorkedProject"]["threadCount"], 2);
        drop(db);
        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
