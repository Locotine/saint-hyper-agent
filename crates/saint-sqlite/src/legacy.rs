//! Upgrade databases carrying the retired Effect SQL migration tracker.
use crate::SqliteStoreError;
use rusqlite::{params, Connection};
use serde_json::{json, Value};

const HISTORY: &str = include_str!("legacy.sql");
type Result<T> = std::result::Result<T, SqliteStoreError>;

fn history() -> impl Iterator<Item = (i64, &'static str, &'static str)> {
    HISTORY.split("-- migration ").skip(1).map(|chunk| {
        let (header, sql) = chunk.split_once('\n').expect("migration header");
        let (id, name) = header.trim().split_once(' ').expect("migration name");
        (id.parse().expect("migration id"), name, sql)
    })
}

// TypeScript guarded additive changes with pragma_table_info. Some imported
// databases already have later columns, even when the tracker is behind.
fn apply_sql(db: &Connection, sql: &str) -> Result<()> {
    let mut parts = sql.split("-- add ");
    db.execute_batch(parts.next().unwrap())?;
    for part in parts {
        let (line, rest) = part.split_once('\n').expect("column definition");
        let (table, definition) = line.trim().split_once(' ').unwrap();
        let (column, _) = definition.split_once(' ').unwrap();
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
            [table, column],
            |r| r.get(0),
        )?;
        if !exists {
            db.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {definition}"))?;
        }
        db.execute_batch(rest)?;
    }
    Ok(())
}

pub(super) fn upgrade(db: &Connection) -> Result<()> {
    if !db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='effect_sql_migrations')",[],|r|r.get::<_,bool>(0))? {return Ok(())}
    let mut query =
        db.prepare("SELECT migration_id,name FROM effect_sql_migrations ORDER BY migration_id")?;
    let applied = query
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if applied.is_empty() {
        return Ok(());
    }
    let mut steps = history();
    for (id, recorded) in applied {
        let Some((expected, name, _)) = steps.next() else {
            return Err(SqliteStoreError::Lineage(id));
        };
        if id != expected {
            return Err(SqliteStoreError::Lineage(id));
        }
        if recorded != name {
            if id != 32 && !(id == 54 && recorded == "ProjectPullRequestPins") {
                return Err(SqliteStoreError::Lineage(id));
            }
            db.execute(
                "UPDATE effect_sql_migrations SET name=? WHERE migration_id=?",
                params![name, id],
            )?;
        }
    }
    for (id, name, sql) in steps {
        match id {
            35 => normalize_models(db)?,
            121 | 122 => automation(db, id == 122)?,
            _ => apply_sql(db, sql)?,
        }
        db.execute(
            "INSERT INTO effect_sql_migrations(migration_id,name) VALUES (?,?)",
            params![id, name],
        )?;
    }
    Ok(())
}

fn text(v: &Value) -> Option<&str> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn normalize_model(v: &mut Value) {
    let Some(model) = text(&v["model"]) else {
        return;
    };
    let instance = text(&v["instanceId"]);
    let original = text(&v["provider"]).or(instance).unwrap_or_default();
    let label = original.to_ascii_lowercase();
    let lower = model.to_ascii_lowercase();
    // Frozen discriminator for ambiguous provider-less rows in migration 35.
    // These historical Factory-only slugs never feed the live model catalog.
    let factory_only = matches!(
        lower.as_str(),
        "claude-opus-4-8-fast"
            | "claude-opus-4-7-fast"
            | "claude-opus-4-5-20251101"
            | "claude-sonnet-4-5-20250929"
            | "claude-haiku-4-5-20251001"
            | "gpt-5.5-fast"
            | "gpt-5.5-pro"
            | "gpt-5.4-fast"
            | "gpt-5.3-codex-fast"
            | "gemini-3.1-pro-preview"
            | "gemini-3-flash-preview"
            | "glm-5.2-fast"
            | "glm-5.1"
            | "nemotron-3-ultra"
            | "kimi-k2.6"
            | "deepseek-v4-pro"
            | "deepseek-v4-flash-0731"
            | "minimax-m3"
            | "minimax-m2.7"
    );
    let aliases = [
        ("devin", "devin"),
        ("opencode", "opencode"),
        ("kilo", "opencode"),
        ("cursor", "cursor"),
        ("antigravity", "antigravity"),
        ("claude", "claudeAgent"),
        ("anthropic", "claudeAgent"),
        ("gemini", "antigravity"),
        ("google", "antigravity"),
        ("grok", "grok"),
        ("xai", "grok"),
        ("x.ai", "grok"),
        ("windsurf", "devin"),
        ("factory", "droid"),
        ("droid", "droid"),
    ];
    let word = |key: &str| {
        label
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|part| part == key)
    };
    let provider = if word("omp") || label.contains("oh-my-pi") || label.contains("oh my pi") {
        "omp"
    } else if word("pi") {
        "pi"
    } else if let Some((_, p)) = aliases.iter().find(|(key, _)| label.contains(key)) {
        *p
    } else if word("cognition") {
        "devin"
    } else if label.contains("codex") {
        "codex"
    } else if factory_only {
        "droid"
    } else if lower.contains("claude") {
        "claudeAgent"
    } else if lower.contains("gemini") {
        "antigravity"
    } else if lower.contains("grok") {
        "grok"
    } else if lower.contains("devin") {
        "devin"
    } else if instance.is_some() && v.get("provider").is_none() {
        return;
    } else {
        "codex"
    };
    let mut options = v.get("options").filter(|_| original != "gemini").map(|o| {
        o.get(provider)
            .filter(|x| !x.is_null())
            .or_else(|| o.get(original))
            .unwrap_or(o)
            .clone()
    });
    if let Some(Value::Array(rows)) = &options {
        let pairs = rows
            .iter()
            .try_fold(serde_json::Map::new(), |mut out, row| {
                let id = text(&row["id"])?;
                if let Some(value) = row.get("value") {
                    out.insert(id.to_owned(), value.clone());
                } else {
                    out.remove(id);
                }
                Some(out)
            });
        if let Some(pairs) = pairs {
            options = Some(Value::Object(pairs))
        }
    }
    let mut model = match (original, lower.as_str()) {
        ("gemini", "gemini-3.1-pro-preview") => "Gemini 3.1 Pro",
        ("gemini", "gemini-3-flash-preview") => "Gemini 3.5 Flash",
        _ => model,
    };
    if let Some((base, effort)) = model
        .strip_suffix(')')
        .and_then(|s| s.rsplit_once(" ("))
        .filter(|(base, effort)| {
            provider == "antigravity"
                && !base.is_empty()
                && matches!(
                    effort.trim().to_ascii_lowercase().as_str(),
                    "low" | "medium" | "high" | "thinking"
                )
        })
    {
        model = base.trim();
        if options.is_none() || options.as_ref().is_some_and(Value::is_object) {
            options.get_or_insert_with(|| json!({}))["reasoningEffort"] =
                json!(effort.trim().to_lowercase());
        }
    }
    let mut out = json!({"provider":provider,"model":model});
    if let Some(i) = instance.filter(|s| {
        s.len() <= 64
            && s.as_bytes()[0].is_ascii_alphabetic()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    }) {
        out["instanceId"] = json!(i)
    }
    if let Some(o) = options {
        out["options"] = o
    }
    *v = out;
}

fn normalize_models(db: &Connection) -> Result<()> {
    for (table, col) in [
        ("projection_projects", "default_model_selection_json"),
        ("projection_threads", "model_selection_json"),
        ("orchestration_events", "payload_json"),
    ] {
        let mut scan=db.prepare(&format!("SELECT rowid,{col} FROM {table} WHERE rowid>? AND {col} IS NOT NULL ORDER BY rowid LIMIT 128"))?;
        let mut save = db.prepare(&format!("UPDATE {table} SET {col}=? WHERE rowid=?"))?;
        let mut cursor = i64::MIN;
        loop {
            let rows = scan
                .query_map([cursor], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if rows.is_empty() {
                break;
            }
            for (id, raw) in rows {
                cursor = id;
                let old: Value =
                    serde_json::from_str(&raw).map_err(|_| SqliteStoreError::InvalidModel)?;
                let mut v = old.clone();
                if col == "payload_json" {
                    for key in ["modelSelection", "defaultModelSelection"] {
                        if let Some(m) = v.get_mut(key) {
                            normalize_model(m)
                        }
                    }
                } else {
                    normalize_model(&mut v)
                }
                if old != v {
                    save.execute(params![v.to_string(), id])?;
                }
            }
        }
    }
    Ok(())
}

const PROVIDERS: [&str; 11] = [
    "codex",
    "claudeAgent",
    "cursor",
    "antigravity",
    "gemini",
    "grok",
    "droid",
    "kilo",
    "opencode",
    "pi",
    "devin",
];

fn resolve(selection: &Value, options: Option<&Value>) -> (Value, bool) {
    let instance = text(&selection["instanceId"]);
    let known = |s: &&str| PROVIDERS.contains(s);
    let named = selection["provider"].as_str().filter(known);
    let provider = instance.filter(known).or(named);
    let custom = instance.is_some_and(|i| !PROVIDERS.contains(&i));
    let mut safe = text(&selection["model"]).is_some()
        && (instance.is_some()
            || selection["instanceId"].is_null()
            || selection["instanceId"] == "");
    if !custom {
        safe &= provider.is_some()
            && selection
                .get("provider")
                .map_or(true, |p| p.as_str() == provider);
        if let Some(options) = options.filter(|o| !o.is_null()) {
            let p = provider.unwrap_or_default();
            let o = &options[p];
            let keys: &[&str] = match p {
                "codex" => &["accountId", "homePath", "shadowHomePath"],
                "claudeAgent" => &["homePath"],
                "cursor" => &["apiEndpoint"],
                "kilo" | "opencode" => &["serverUrl", "serverPassword"],
                "pi" => &["agentDir"],
                _ => &[],
            };
            safe &= options.is_object()
                && (o.is_null() || o.is_object())
                && o.get("environment").is_none()
                && keys.iter().all(|k| o.get(*k).is_none());
        }
    }
    if safe {
        let mut out = selection.clone();
        out.as_object_mut().unwrap().remove("provider");
        out["instanceId"] = json!(instance.or(provider));
        return (out, true);
    }
    let mut configured = PROVIDERS
        .into_iter()
        .filter(|p| options.is_some_and(|o| o.get(*p).is_some()));
    let single = configured.next().filter(|_| configured.next().is_none());
    let p = provider.or(single).unwrap_or("codex");
    (
        json!({"instanceId":format!("saint_unresolved_automation_{p}"),"model":text(&selection["model"]).unwrap_or("legacy-automation-unresolved")}),
        false,
    )
}

fn valid_date(v: &Value) -> bool {
    v.as_str()
        .is_some_and(|s| s.ends_with('Z') && chrono::DateTime::parse_from_rfc3339(s).is_ok())
}
fn valid_capability(v: &Value) -> bool {
    matches!(
        v.as_str(),
        Some("send-turn" | "create-worktree" | "full-access")
    )
}

// Migration 122 uses Schema.is on the decoded snapshot. Its canonicalSelection
// strips provider, a required field of every decoded ModelSelection variant.
// Affected snapshots therefore cannot authorize an active run, even for {} options.
fn unresolved_snapshot(v: Value, created: String) -> Value {
    let mut configured = PROVIDERS
        .into_iter()
        .filter(|p| v["providerOptions"].get(*p).is_some());
    let first = configured.next();
    let p = [
        &v["provider"],
        &v["modelSelection"]["instanceId"],
        &v["modelSelection"]["provider"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .find(|p| PROVIDERS.contains(p))
    .or(first.filter(|_| configured.next().is_none()))
    .unwrap_or("codex");
    let mut caps = Vec::new();
    for cap in v["allowedCapabilities"].as_array().into_iter().flatten() {
        if valid_capability(cap) && !caps.contains(&cap) {
            caps.push(cap)
        }
    }
    let fallback = json!(created);
    let mut out = json!({"provider":p,"modelSelection":{"instanceId":format!("saint_unresolved_automation_{p}"),"model":text(&v["modelSelection"]["model"]).unwrap_or("legacy-automation-unresolved")},
        "allowedCapabilities":caps,"createdAt":if valid_date(&v["createdAt"]){v["createdAt"].clone()}else if valid_date(&fallback){fallback}else{json!("1970-01-01T00:00:00.000Z")},
        "runtimeMode":if v["runtimeMode"]=="full-access"{"full-access"}else{"approval-required"},
        "interactionMode":if v["interactionMode"]=="plan"{"plan"}else{"default"},
        "worktreeMode":match v["worktreeMode"].as_str(){Some("local")=>"local",Some("worktree")=>"worktree",_=>"auto"}});
    if v["completionPolicyVersion"].is_u64() {
        out["completionPolicyVersion"] = v["completionPolicyVersion"].clone()
    }
    out
}

fn automation(db: &Connection, runs: bool) -> Result<()> {
    let (query, key) = if runs {
        (
            "SELECT run_id,permission_snapshot_json,created_at FROM automation_runs WHERE NOT json_valid(permission_snapshot_json) OR json_type(permission_snapshot_json,'$.providerOptions') IS NOT NULL",
            "run_id",
        )
    } else {
        (
            "SELECT automation_id,model_selection_json,provider_options_json FROM automation_definitions WHERE provider_options_json IS NOT NULL",
            "automation_id",
        )
    };
    let mut scan = db.prepare(query)?;
    let mut stop=db.prepare(&format!("UPDATE automation_runs SET status='interrupted',error=COALESCE(error,'Automation stopped during provider account migration because its saved account could not be mapped safely.'),finished_at=?1,updated_at=?1,lease_expires_at=NULL,claimed_by=NULL WHERE {key}=?2 AND status IN ('pending','claimed','running','waiting-for-approval')"))?;
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let rows = scan
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, raw, extra) in rows {
        let v = serde_json::from_str(&raw).unwrap_or(Value::Null);
        let (out, safe) = if runs {
            (unresolved_snapshot(v, extra), false)
        } else {
            resolve(
                &v,
                Some(&serde_json::from_str(&extra).unwrap_or(Value::Bool(false))),
            )
        };
        let sql = if runs {
            "UPDATE automation_runs SET permission_snapshot_json=? WHERE run_id=?"
        } else if safe {
            "UPDATE automation_definitions SET model_selection_json=?,provider_options_json=NULL WHERE automation_id=?"
        } else {
            "UPDATE automation_definitions SET model_selection_json=?,provider_options_json=NULL,enabled=0,next_run_at=NULL WHERE automation_id=?"
        };
        db.execute(sql, params![out.to_string(), id])?;
        if !safe {
            stop.execute(params![now, id])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SqliteStore;

    #[test]
    fn rejects_unknown_histories_and_repairs_known_names() {
        let db = SqliteStore::open_in_memory().unwrap();
        db.run_migrations().unwrap();
        let c = db.connection();
        for (id, name, _) in history() {
            let recorded = match id {
                32 => "ReconcileLegacyT3SchemaImport",
                54 => "ProjectPullRequestPins",
                _ => name,
            };
            c.execute(
                "INSERT INTO effect_sql_migrations(migration_id,name) VALUES (?,?)",
                params![id, recorded],
            )
            .unwrap();
        }
        c.execute_batch(
            "INSERT INTO effect_sql_migrations(migration_id,name) VALUES (146,'Future')",
        )
        .unwrap();
        assert!(matches!(
            db.run_migrations(),
            Err(SqliteStoreError::Lineage(146))
        ));
        let name = |id: i64| {
            c.query_row(
                "SELECT name FROM effect_sql_migrations WHERE migration_id=?",
                [id],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
        };
        assert_eq!(name(54), "ProjectPullRequestPins");
        c.execute_batch("DELETE FROM effect_sql_migrations WHERE migration_id=146")
            .unwrap();
        db.run_migrations().unwrap();
        assert_eq!(name(54), "DurableProviderCommandDelivery");
        assert_eq!(name(32), "ReconcileImportedSchemaLineage");
        c.execute_batch("DELETE FROM effect_sql_migrations WHERE migration_id=93")
            .unwrap();
        assert!(matches!(
            db.run_migrations(),
            Err(SqliteStoreError::Lineage(94))
        ));
    }

    #[test]
    fn rollback_preserves_tracker_and_rows_on_conversion_failure() {
        let db = SqliteStore::open_in_memory().unwrap();
        let c = db.connection();
        c.execute_batch("CREATE TABLE effect_sql_migrations(migration_id INTEGER PRIMARY KEY,name TEXT NOT NULL);").unwrap();
        for (id, name, sql) in history().take(33) {
            apply_sql(c, sql).unwrap();
            c.execute(
                "INSERT INTO effect_sql_migrations VALUES (?,?)",
                params![id, name],
            )
            .unwrap();
        }
        c.execute_batch("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,default_model_selection_json) VALUES ('p','Legacy','/p','[]','x','x','invalid');").unwrap();
        assert!(matches!(
            db.run_migrations(),
            Err(SqliteStoreError::InvalidModel)
        ));
        assert_eq!(
            c.query_row(
                "SELECT max(migration_id) FROM effect_sql_migrations",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            33
        );
        assert_eq!(
            c.query_row(
                "SELECT default_model_selection_json FROM projection_projects",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "invalid"
        );
        c.execute_batch("UPDATE projection_projects SET default_model_selection_json=NULL")
            .unwrap();
        db.run_migrations().unwrap();
    }

    #[test]
    fn replay_matches_canonical_schema() {
        let db = SqliteStore::open_in_memory().unwrap();
        let c = db.connection();
        c.execute_batch("CREATE TABLE effect_sql_migrations(migration_id integer PRIMARY KEY NOT NULL, created_at datetime NOT NULL DEFAULT current_timestamp,name VARCHAR(255) NOT NULL);").unwrap();
        let (id, name, sql) = history().next().unwrap();
        apply_sql(c, sql).unwrap();
        c.execute(
            "INSERT INTO effect_sql_migrations(migration_id,name) VALUES (?,?)",
            params![id, name],
        )
        .unwrap();
        db.run_migrations().unwrap();
        db.run_migrations().unwrap();
        assert_eq!(
            c.query_row("SELECT count(*) FROM effect_sql_migrations", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            145
        );
        let canonical = SqliteStore::open_in_memory().unwrap();
        canonical.run_migrations().unwrap();
        let objects = |db: &Connection| {
            db.prepare(
                "SELECT name FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        };
        assert_eq!(objects(c), objects(canonical.connection()));
    }
    #[test]
    fn account_changes_are_not_silently_redirected() {
        let snapshot = unresolved_snapshot(
            json!({"provider":"codex","modelSelection":{"provider":"codex","model":"m"},"providerOptions":{}}),
            "2026-01-01T00:00:00Z".into(),
        );
        assert_eq!(
            snapshot["modelSelection"]["instanceId"],
            "saint_unresolved_automation_codex"
        );
        let model = json!({"provider":"codex","model":"m"});
        let (out, safe) = resolve(&model, Some(&json!({"codex":{"accountId":"old"}})));
        assert!(!safe);
        assert_eq!(out["instanceId"], "saint_unresolved_automation_codex");
        assert_eq!(
            resolve(&model, None),
            (json!({"model":"m","instanceId":"codex"}), true)
        );
        let mut m = json!({"provider":"codex","model":"m","options":[{"id":"reasoningEffort","value":"high"}]});
        normalize_model(&mut m);
        assert_eq!(m["options"]["reasoningEffort"], "high");
        let mut m = json!({"model":"glm-5.1"});
        normalize_model(&mut m);
        assert_eq!(m["provider"], "droid");
        let mut m = json!({"provider":"antigravity","model":"Gemini (Preview)"});
        normalize_model(&mut m);
        assert_eq!(m["model"], "Gemini (Preview)");
    }
}
