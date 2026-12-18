//! Full native SQLite CRUD repositories backing Saint's standalone Rust server.

#![allow(clippy::too_many_arguments)]

use chrono::Utc;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{SqliteStore, SqliteStoreError};

pub(crate) fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub(crate) fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = String::from("{");
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into()));
                out.push(':');
                out.push_str(&canonical_json(&map[k]));
            }
            out.push('}');
            out
        }
        Value::Array(arr) => {
            let mut out = String::from("[");
            for (i, v) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json(v));
            }
            out.push(']');
            out
        }
        _ => serde_json::to_string(value).unwrap_or_else(|_| "null".into()),
    }
}

// ---------------------------------------------------------------------------
// Auth Pairing Links & Sessions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthPairingLinkRow {
    pub id: String,
    pub credential: String,
    pub method: String,
    pub role: String,
    pub subject: String,
    pub label: Option<String>,
    pub created_at: String,
    pub expires_at: String,
    pub consumed_at: Option<String>,
    pub revoked_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthSessionRow {
    pub session_id: String,
    pub subject: String,
    pub role: String,
    pub method: String,
    pub client_label: Option<String>,
    pub client_ip_address: Option<String>,
    pub client_user_agent: Option<String>,
    pub client_device_type: String,
    pub client_os: Option<String>,
    pub client_browser: Option<String>,
    pub issued_at: String,
    pub expires_at: String,
    pub last_connected_at: Option<String>,
    pub revoked_at: Option<String>,
}

impl SqliteStore {
    pub fn insert_pairing_link(&self, row: &AuthPairingLinkRow) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "INSERT INTO auth_pairing_links (id, credential, method, role, subject, label, created_at, expires_at, consumed_at, revoked_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                row.id,
                row.credential,
                row.method,
                row.role,
                row.subject,
                row.label,
                row.created_at,
                row.expires_at,
                row.consumed_at,
                row.revoked_at
            ],
        )?;
        Ok(())
    }

    pub fn consume_pairing_link(
        &self,
        credential: &str,
        now: &str,
    ) -> Result<Option<AuthPairingLinkRow>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, credential, method, role, subject, label, created_at, expires_at, consumed_at, revoked_at
             FROM auth_pairing_links
             WHERE credential = ?1 AND consumed_at IS NULL AND revoked_at IS NULL AND expires_at > ?2",
        )?;
        let found = stmt
            .query_row(params![credential, now], |r| {
                Ok(AuthPairingLinkRow {
                    id: r.get(0)?,
                    credential: r.get(1)?,
                    method: r.get(2)?,
                    role: r.get(3)?,
                    subject: r.get(4)?,
                    label: r.get(5)?,
                    created_at: r.get(6)?,
                    expires_at: r.get(7)?,
                    consumed_at: r.get(8)?,
                    revoked_at: r.get(9)?,
                })
            })
            .optional()?;
        if let Some(link) = found {
            self.conn.execute(
                "UPDATE auth_pairing_links SET consumed_at = ?1 WHERE id = ?2",
                params![now, link.id],
            )?;
            Ok(Some(link))
        } else {
            Ok(None)
        }
    }

    pub fn insert_auth_session(&self, row: &AuthSessionRow) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "INSERT INTO auth_sessions (session_id, subject, role, method, client_label, client_ip_address, client_user_agent, client_device_type, client_os, client_browser, issued_at, expires_at, last_connected_at, revoked_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                row.session_id,
                row.subject,
                row.role,
                row.method,
                row.client_label,
                row.client_ip_address,
                row.client_user_agent,
                row.client_device_type,
                row.client_os,
                row.client_browser,
                row.issued_at,
                row.expires_at,
                row.last_connected_at,
                row.revoked_at
            ],
        )?;
        Ok(())
    }

    pub fn get_active_auth_session(
        &self,
        session_id: &str,
        now: &str,
    ) -> Result<Option<AuthSessionRow>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT session_id, subject, role, method, client_label, client_ip_address, client_user_agent, client_device_type, client_os, client_browser, issued_at, expires_at, last_connected_at, revoked_at
             FROM auth_sessions
             WHERE session_id = ?1 AND revoked_at IS NULL AND expires_at > ?2",
        )?;
        stmt.query_row(params![session_id, now], |r| {
            Ok(AuthSessionRow {
                session_id: r.get(0)?,
                subject: r.get(1)?,
                role: r.get(2)?,
                method: r.get(3)?,
                client_label: r.get(4)?,
                client_ip_address: r.get(5)?,
                client_user_agent: r.get(6)?,
                client_device_type: r.get(7)?,
                client_os: r.get(8)?,
                client_browser: r.get(9)?,
                issued_at: r.get(10)?,
                expires_at: r.get(11)?,
                last_connected_at: r.get(12)?,
                revoked_at: r.get(13)?,
            })
        })
        .optional()
        .map_err(Into::into)
    }

    pub fn list_active_pairing_links(
        &self,
        now: &str,
    ) -> Result<Vec<AuthPairingLinkRow>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, credential, method, role, subject, label, created_at, expires_at, consumed_at, revoked_at
             FROM auth_pairing_links
             WHERE consumed_at IS NULL AND revoked_at IS NULL AND expires_at > ?1
             ORDER BY created_at DESC",
        )?;
        let rows = stmt
            .query_map(params![now], |r| {
                Ok(AuthPairingLinkRow {
                    id: r.get(0)?,
                    credential: r.get(1)?,
                    method: r.get(2)?,
                    role: r.get(3)?,
                    subject: r.get(4)?,
                    label: r.get(5)?,
                    created_at: r.get(6)?,
                    expires_at: r.get(7)?,
                    consumed_at: r.get(8)?,
                    revoked_at: r.get(9)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn revoke_pairing_link(&self, id: &str) -> Result<bool, SqliteStoreError> {
        let changed = self.conn.execute(
            "UPDATE auth_pairing_links SET revoked_at = ?1 WHERE id = ?2 AND revoked_at IS NULL",
            params![now_iso(), id],
        )?;
        Ok(changed > 0)
    }

    pub fn revoke_auth_session(&self, session_id: &str) -> Result<bool, SqliteStoreError> {
        let changed = self.conn.execute(
            "UPDATE auth_sessions SET revoked_at = ?1 WHERE session_id = ?2 AND revoked_at IS NULL",
            params![now_iso(), session_id],
        )?;
        Ok(changed > 0)
    }

    pub fn revoke_other_auth_sessions(&self, keep_session_id: &str) -> Result<usize, SqliteStoreError> {
        let changed = self.conn.execute(
            "UPDATE auth_sessions SET revoked_at = ?1 WHERE session_id != ?2 AND revoked_at IS NULL",
            params![now_iso(), keep_session_id],
        )?;
        Ok(changed)
    }

    pub fn list_active_auth_sessions(&self, now: &str) -> Result<Vec<AuthSessionRow>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT session_id, subject, role, method, client_label, client_ip_address, client_user_agent, client_device_type, client_os, client_browser, issued_at, expires_at, last_connected_at, revoked_at
             FROM auth_sessions
             WHERE revoked_at IS NULL AND expires_at > ?1
             ORDER BY issued_at DESC",
        )?;
        let rows = stmt
            .query_map(params![now], |r| {
                Ok(AuthSessionRow {
                    session_id: r.get(0)?,
                    subject: r.get(1)?,
                    role: r.get(2)?,
                    method: r.get(3)?,
                    client_label: r.get(4)?,
                    client_ip_address: r.get(5)?,
                    client_user_agent: r.get(6)?,
                    client_device_type: r.get(7)?,
                    client_os: r.get(8)?,
                    client_browser: r.get(9)?,
                    issued_at: r.get(10)?,
                    expires_at: r.get(11)?,
                    last_connected_at: r.get(12)?,
                    revoked_at: r.get(13)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // -----------------------------------------------------------------------
    // Projection Projects / Threads / Spaces / Messages
    // -----------------------------------------------------------------------

    pub fn upsert_project(
        &self,
        project_id: &str,
        kind: &str,
        title: &str,
        workspace_root: &str,
        default_model_selection_json: Option<&str>,
        scripts_json: &str,
        is_pinned: bool,
        space_id: Option<&str>,
        created_at: &str,
        updated_at: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "INSERT INTO projection_projects (project_id, kind, title, workspace_root, scripts_json, created_at, updated_at, deleted_at, default_model_selection_json, is_pinned, space_id, additional_folders_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?9, ?10, '[]')
             ON CONFLICT(project_id) DO UPDATE SET
               kind = excluded.kind,
               title = excluded.title,
               workspace_root = excluded.workspace_root,
               scripts_json = excluded.scripts_json,
               updated_at = excluded.updated_at,
               default_model_selection_json = excluded.default_model_selection_json,
               is_pinned = excluded.is_pinned,
               space_id = excluded.space_id,
               deleted_at = NULL",
            params![
                project_id,
                kind,
                title,
                workspace_root,
                scripts_json,
                created_at,
                updated_at,
                default_model_selection_json,
                if is_pinned { 1 } else { 0 },
                space_id
            ],
        )?;
        Ok(())
    }

    pub fn find_project_by_workspace_root(&self, workspace_root: &str) -> Result<Option<String>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT project_id FROM projection_projects WHERE workspace_root = ?1 AND deleted_at IS NULL",
                params![workspace_root],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn get_project_json(&self, project_id: &str) -> Result<Option<Value>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT project_id, kind, title, workspace_root, scripts_json, created_at, updated_at, default_model_selection_json, is_pinned, space_id, additional_folders_json
                 FROM projection_projects WHERE project_id = ?1 AND deleted_at IS NULL",
                params![project_id],
                |r| {
                    let scripts: Value = serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_else(|_| json!([]));
                    let default_model: Value = r.get::<_, Option<String>>(7)?
                        .and_then(|s| serde_json::from_str(&s).ok())
                        .unwrap_or(Value::Null);
                    let additional_folders: Value = serde_json::from_str(&r.get::<_, String>(10)?).unwrap_or_else(|_| json!([]));
                    Ok(json!({
                        "id": r.get::<_, String>(0)?,
                        "kind": r.get::<_, String>(1)?,
                        "title": r.get::<_, String>(2)?,
                        "workspaceRoot": r.get::<_, String>(3)?,
                        "scripts": scripts,
                        "createdAt": r.get::<_, String>(5)?,
                        "updatedAt": r.get::<_, String>(6)?,
                        "defaultModelSelection": default_model,
                        "isPinned": r.get::<_, i64>(8)? != 0,
                        "spaceId": r.get::<_, Option<String>>(9)?,
                        "additionalFolders": additional_folders,
                        // Only live rows are read (`deleted_at IS NULL`).
                        "deletedAt": Value::Null,
                    }))
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_projects_json(&self) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT project_id, kind, title, workspace_root, scripts_json, created_at, updated_at, default_model_selection_json, is_pinned, space_id, additional_folders_json
             FROM projection_projects WHERE deleted_at IS NULL ORDER BY is_pinned DESC, created_at ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let scripts: Value = serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_else(|_| json!([]));
                let default_model: Value = r.get::<_, Option<String>>(7)?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or(Value::Null);
                let additional_folders: Value = serde_json::from_str(&r.get::<_, String>(10)?).unwrap_or_else(|_| json!([]));
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "kind": r.get::<_, String>(1)?,
                    "title": r.get::<_, String>(2)?,
                    "workspaceRoot": r.get::<_, String>(3)?,
                    "scripts": scripts,
                    "createdAt": r.get::<_, String>(5)?,
                    "updatedAt": r.get::<_, String>(6)?,
                    "defaultModelSelection": default_model,
                    "isPinned": r.get::<_, i64>(8)? != 0,
                    "spaceId": r.get::<_, Option<String>>(9)?,
                    "additionalFolders": additional_folders,
                    // Only live rows are read (`deleted_at IS NULL`).
                    "deletedAt": Value::Null,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn soft_delete_project(&self, project_id: &str) -> Result<bool, SqliteStoreError> {
        let now = now_iso();
        let changed = self.conn.execute(
            "UPDATE projection_projects SET deleted_at = ?1, updated_at = ?1 WHERE project_id = ?2 AND deleted_at IS NULL",
            params![now, project_id],
        )?;
        Ok(changed > 0)
    }

    pub fn upsert_thread(
        &self,
        thread_id: &str,
        project_id: &str,
        title: &str,
        model_selection_json: &str,
        runtime_mode: &str,
        interaction_mode: &str,
        branch: Option<&str>,
        worktree_path: Option<&str>,
        env_mode: &str,
        created_at: &str,
        updated_at: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "INSERT INTO projection_threads (thread_id, project_id, title, branch, worktree_path, created_at, updated_at, deleted_at, runtime_mode, interaction_mode, model_selection_json, env_mode)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?9, ?10, ?11)
             ON CONFLICT(thread_id) DO UPDATE SET
               title = excluded.title,
               branch = COALESCE(excluded.branch, projection_threads.branch),
               worktree_path = COALESCE(excluded.worktree_path, projection_threads.worktree_path),
               updated_at = excluded.updated_at,
               runtime_mode = excluded.runtime_mode,
               interaction_mode = excluded.interaction_mode,
               model_selection_json = excluded.model_selection_json,
               deleted_at = NULL",
            params![
                thread_id,
                project_id,
                title,
                branch,
                worktree_path,
                created_at,
                updated_at,
                runtime_mode,
                interaction_mode,
                model_selection_json,
                env_mode
            ],
        )?;
        Ok(())
    }

    pub fn update_thread_meta(
        &self,
        thread_id: &str,
        title: Option<&str>,
        model_selection_json: Option<&str>,
        branch: Option<&str>,
        worktree_path: Option<&str>,
        updated_at: &str,
    ) -> Result<bool, SqliteStoreError> {
        let changed = self.conn.execute(
            "UPDATE projection_threads SET
               title = COALESCE(?1, title),
               model_selection_json = COALESCE(?2, model_selection_json),
               branch = COALESCE(?3, branch),
               worktree_path = COALESCE(?4, worktree_path),
               updated_at = ?5
             WHERE thread_id = ?6 AND deleted_at IS NULL",
            params![title, model_selection_json, branch, worktree_path, updated_at, thread_id],
        )?;
        Ok(changed > 0)
    }

    pub fn set_thread_archived(&self, thread_id: &str, archived: bool) -> Result<bool, SqliteStoreError> {
        let now = now_iso();
        let archived_at = if archived { Some(now.clone()) } else { None };
        let changed = self.conn.execute(
            "UPDATE projection_threads SET archived_at = ?1, updated_at = ?2 WHERE thread_id = ?3 AND deleted_at IS NULL",
            params![archived_at, now, thread_id],
        )?;
        Ok(changed > 0)
    }

    pub fn set_thread_pinned(&self, thread_id: &str, pinned: bool) -> Result<bool, SqliteStoreError> {
        let changed = self.conn.execute(
            "UPDATE projection_threads SET is_pinned = ?1, updated_at = ?2 WHERE thread_id = ?3 AND deleted_at IS NULL",
            params![if pinned { 1 } else { 0 }, now_iso(), thread_id],
        )?;
        Ok(changed > 0)
    }

    pub fn soft_delete_thread(&self, thread_id: &str) -> Result<bool, SqliteStoreError> {
        let now = now_iso();
        let changed = self.conn.execute(
            "UPDATE projection_threads SET deleted_at = ?1, updated_at = ?1 WHERE thread_id = ?2 AND deleted_at IS NULL",
            params![now, thread_id],
        )?;
        Ok(changed > 0)
    }

    pub fn list_threads_json(&self) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT thread_id, project_id, title, branch, worktree_path, latest_turn_id, created_at, updated_at, runtime_mode, interaction_mode, model_selection_json, env_mode, archived_at, is_pinned, parent_thread_id, goal
             FROM projection_threads WHERE deleted_at IS NULL ORDER BY updated_at DESC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let model_selection: Value = r.get::<_, Option<String>>(10)?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_else(|| json!({ "provider": "codex", "model": "gpt-5.4", "options": { "reasoningEffort": "medium" } }));
                let mut obj = json!({
                    "id": r.get::<_, String>(0)?,
                    "projectId": r.get::<_, String>(1)?,
                    "title": r.get::<_, String>(2)?,
                    "branch": r.get::<_, Option<String>>(3)?,
                    "worktreePath": r.get::<_, Option<String>>(4)?,
                    "latestTurn": Value::Null,
                    "createdAt": r.get::<_, String>(6)?,
                    "updatedAt": r.get::<_, String>(7)?,
                    "runtimeMode": r.get::<_, String>(8)?,
                    "interactionMode": r.get::<_, String>(9)?,
                    "modelSelection": model_selection,
                    "envMode": r.get::<_, String>(11)?,
                    "archivedAt": r.get::<_, Option<String>>(12)?,
                    "isPinned": r.get::<_, i64>(13)? != 0,
                    "parentThreadId": r.get::<_, Option<String>>(14)?,
                    // Only live rows are read (`deleted_at IS NULL`).
                    "deletedAt": Value::Null,
                    "handoff": Value::Null,
                    "messages": [],
                    "activities": [],
                    "proposedPlans": [],
                    "checkpoints": [],
                    "session": Value::Null,
                    "pendingApprovalCount": 0,
                    "pendingUserInputCount": 0,
                    "hasActionableProposedPlan": false,
                });
                if let Some(goal) = r.get::<_, Option<String>>(15)? {
                    if !goal.trim().is_empty() {
                        obj["goal"] = Value::String(goal);
                    }
                }
                Ok(obj)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Message-content search over live threads: one row per thread (its best user hit,
    /// else assistant), newest thread first. Every token must appear in the message.
    /// Returns `(thread_id, body, match_count)`.
    pub fn search_thread_messages(
        &self,
        tokens: &[String],
        limit: usize,
    ) -> Result<Vec<(String, String, i64)>, SqliteStoreError> {
        if tokens.is_empty() {
            return Ok(Vec::new());
        }
        // Settled bodies live in `text`, or JSON-encoded in `text_json` when they carry NULs
        // or lone surrogates. `instr` avoids LIKE wildcards; SQLite `lower` is ASCII-only.
        let predicates = (0..tokens.len())
            .map(|i| format!("instr(lower(COALESCE(json_extract(messages.text_json, '$'), messages.text)), ?{}) > 0", i + 1))
            .collect::<Vec<_>>()
            .join(" AND ");
        let sql = format!(
            "WITH hits AS (
               SELECT messages.thread_id, messages.message_id, messages.role, messages.created_at,
                      COALESCE(json_extract(messages.text_json, '$'), messages.text) AS body,
                      threads.updated_at AS thread_updated_at
               FROM projection_thread_messages AS messages
               INNER JOIN projection_threads AS threads ON threads.thread_id = messages.thread_id
               INNER JOIN projection_projects AS projects ON projects.project_id = threads.project_id
               WHERE threads.deleted_at IS NULL
                 AND threads.archived_at IS NULL
                 AND threads.parent_thread_id IS NULL
                 AND projects.deleted_at IS NULL
                 AND messages.is_streaming = 0
                 AND messages.role IN ('user', 'assistant')
                 AND {predicates}
             ),
             ranked AS (
               SELECT thread_id, body, thread_updated_at,
                      COUNT(*) OVER (PARTITION BY thread_id) AS match_count,
                      ROW_NUMBER() OVER (
                        PARTITION BY thread_id
                        ORDER BY CASE role WHEN 'user' THEN 0 ELSE 1 END, created_at DESC, message_id
                      ) AS thread_rank
               FROM hits
             )
             SELECT thread_id, body, match_count FROM ranked
             WHERE thread_rank = 1
             ORDER BY thread_updated_at DESC, thread_id
             LIMIT ?{}",
            tokens.len() + 1
        );
        let mut values: Vec<rusqlite::types::Value> =
            tokens.iter().map(|t| rusqlite::types::Value::Text(t.clone())).collect();
        values.push(rusqlite::types::Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX)));
        let mut statement = self.conn.prepare(&sql)?;
        let rows = statement
            .query_map(rusqlite::params_from_iter(values), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default(), r.get::<_, i64>(2)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Every pull request a thread watches for "Auto-fix CI", as contract JSON.
    pub fn list_pull_request_auto_fix_json(&self, thread_id: &str) -> Result<Vec<Value>, SqliteStoreError> {
        let mut statement = self.conn.prepare(
            "SELECT thread_id, pull_request_url, requested_pull_request_url, status, pause_reason,
                    attempts, last_handled_head_sha, updated_at
             FROM pull_request_auto_fix WHERE thread_id = ?1 ORDER BY pull_request_url",
        )?;
        let rows = statement
            .query_map(params![thread_id], |r| {
                let mut state = json!({
                    "threadId": r.get::<_, String>(0)?,
                    "pullRequestUrl": r.get::<_, String>(1)?,
                    "status": r.get::<_, String>(3)?,
                    "pauseReason": r.get::<_, Option<String>>(4)?,
                    "attempts": r.get::<_, i64>(5)?.max(0),
                    "lastHandledHeadSha": r.get::<_, Option<String>>(6)?,
                    "updatedAt": r.get::<_, String>(7)?,
                });
                if let Some(requested) = r.get::<_, Option<String>>(2)? {
                    state["requestedPullRequestUrl"] = Value::String(requested);
                }
                Ok(state)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Turns "Auto-fix CI" off for one pull request of a thread (matching either URL form).
    pub fn delete_pull_request_auto_fix(&self, thread_id: &str, pull_request_url: &str) -> Result<usize, SqliteStoreError> {
        Ok(self.conn.execute(
            "DELETE FROM pull_request_auto_fix
             WHERE thread_id = ?1 AND (pull_request_url = ?2 OR requested_pull_request_url = ?2)",
            params![thread_id, pull_request_url],
        )?)
    }

    /// The provider and resume cursor bound to a thread's provider session, if one started.
    pub fn get_provider_session_binding(
        &self,
        thread_id: &str,
    ) -> Result<Option<(String, Value)>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT provider_name, resume_cursor_json FROM provider_session_runtime WHERE thread_id = ?1",
                params![thread_id],
                |r| {
                    let cursor = r
                        .get::<_, Option<String>>(1)?
                        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                        .unwrap_or(Value::Null);
                    Ok((r.get::<_, String>(0)?, cursor))
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn get_thread_json(&self, thread_id: &str) -> Result<Option<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT thread_id, project_id, title, branch, worktree_path, latest_turn_id, created_at, updated_at, runtime_mode, interaction_mode, model_selection_json, env_mode, archived_at, is_pinned, parent_thread_id, goal
             FROM projection_threads WHERE thread_id = ?1 AND deleted_at IS NULL LIMIT 1",
        )?;
        let mut rows = stmt.query_map([thread_id], |r| {
            let model_selection: Value = r
                .get::<_, Option<String>>(10)?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_else(|| {
                    json!({ "provider": "codex", "model": "gpt-5.4", "options": { "reasoningEffort": "medium" } })
                });
            let mut obj = json!({
                "id": r.get::<_, String>(0)?,
                "projectId": r.get::<_, String>(1)?,
                "title": r.get::<_, String>(2)?,
                "branch": r.get::<_, Option<String>>(3)?,
                "worktreePath": r.get::<_, Option<String>>(4)?,
                "latestTurn": Value::Null,
                "createdAt": r.get::<_, String>(6)?,
                "updatedAt": r.get::<_, String>(7)?,
                "runtimeMode": r.get::<_, String>(8)?,
                "interactionMode": r.get::<_, String>(9)?,
                "modelSelection": model_selection,
                "envMode": r.get::<_, String>(11)?,
                "archivedAt": r.get::<_, Option<String>>(12)?,
                "isPinned": r.get::<_, i64>(13)? != 0,
                "parentThreadId": r.get::<_, Option<String>>(14)?,
                // Only live rows are read (`deleted_at IS NULL`).
                "deletedAt": Value::Null,
                "handoff": Value::Null,
                "messages": [],
                "activities": [],
                "proposedPlans": [],
                "checkpoints": [],
                "session": Value::Null,
                "pendingApprovalCount": 0,
                "pendingUserInputCount": 0,
                "hasActionableProposedPlan": false,
            });
            if let Some(goal) = r.get::<_, Option<String>>(15)? {
                if !goal.trim().is_empty() {
                    obj["goal"] = Value::String(goal);
                }
            }
            Ok(obj)
        })?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    pub fn insert_thread_message(
        &self,
        thread_id: &str,
        message_id: &str,
        turn_id: Option<&str>,
        role: &str,
        text: &str,
        is_streaming: bool,
        created_at: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "INSERT INTO projection_thread_messages (message_id, thread_id, turn_id, role, text, is_streaming, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
             ON CONFLICT(thread_id, message_id) DO UPDATE SET
               text = excluded.text,
               is_streaming = excluded.is_streaming,
               updated_at = excluded.updated_at",
            params![message_id, thread_id, turn_id, role, text, if is_streaming { 1 } else { 0 }, created_at],
        )?;
        Ok(())
    }

    pub fn list_thread_messages_json(&self, thread_id: &str) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT message_id, thread_id, turn_id, role, text, is_streaming, created_at, updated_at
             FROM projection_thread_messages WHERE thread_id = ?1 ORDER BY rowid ASC",
        )?;
        let rows = stmt
            .query_map(params![thread_id], |r| {
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "threadId": r.get::<_, String>(1)?,
                    "turnId": r.get::<_, Option<String>>(2)?,
                    "role": r.get::<_, String>(3)?,
                    "text": r.get::<_, String>(4)?,
                    "streaming": r.get::<_, i64>(5)? != 0,
                    "createdAt": r.get::<_, String>(6)?,
                    "updatedAt": r.get::<_, String>(7)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_spaces_json(&self) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT space_id, name, icon, sort_order, created_at, updated_at
             FROM projection_spaces WHERE deleted_at IS NULL ORDER BY sort_order ASC, created_at ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "name": r.get::<_, String>(1)?,
                    "icon": r.get::<_, String>(2)?,
                    "sortOrder": r.get::<_, i64>(3)?,
                    "createdAt": r.get::<_, String>(4)?,
                    "updatedAt": r.get::<_, String>(5)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // -----------------------------------------------------------------------
    // Todos
    // -----------------------------------------------------------------------

    pub fn create_todo(
        &self,
        todo_id: &str,
        title: &str,
        notes: &str,
        priority: &str,
        project_id: Option<&str>,
        due_date: Option<&str>,
    ) -> Result<Value, SqliteStoreError> {
        let now = now_iso();
        self.conn.execute(
            "INSERT INTO todos (todo_id, title, notes, priority, project_id, due_date, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
            params![todo_id, title, notes, priority, project_id, due_date, now],
        )?;
        Ok(json!({
            "id": todo_id,
            "title": title,
            "notes": notes,
            "priority": priority,
            "projectId": project_id,
            "dueDate": due_date,
            "threadId": Value::Null,
            "delegationBaseTurnId": Value::Null,
            "linkedAt": Value::Null,
            "completedAt": Value::Null,
            "createdAt": now,
            "updatedAt": now,
            "ownerClientId": Value::Null,
        }))
    }

    pub fn list_todos_json(&self) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT todo_id, title, notes, priority, project_id, due_date, thread_id, delegation_base_turn_id, linked_at, completed_at, created_at, updated_at, owner_client_id
             FROM todos ORDER BY created_at DESC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "title": r.get::<_, String>(1)?,
                    "notes": r.get::<_, String>(2)?,
                    "priority": r.get::<_, String>(3)?,
                    "projectId": r.get::<_, Option<String>>(4)?,
                    "dueDate": r.get::<_, Option<String>>(5)?,
                    "threadId": r.get::<_, Option<String>>(6)?,
                    "delegationBaseTurnId": r.get::<_, Option<String>>(7)?,
                    "linkedAt": r.get::<_, Option<String>>(8)?,
                    "completedAt": r.get::<_, Option<String>>(9)?,
                    "createdAt": r.get::<_, String>(10)?,
                    "updatedAt": r.get::<_, String>(11)?,
                    "ownerClientId": r.get::<_, Option<String>>(12)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn update_todo(
        &self,
        todo_id: &str,
        title: Option<&str>,
        notes: Option<&str>,
        priority: Option<&str>,
        completed: Option<bool>,
    ) -> Result<Option<Value>, SqliteStoreError> {
        let now = now_iso();
        let completed_at = match completed {
            Some(true) => Some(Some(now.clone())),
            Some(false) => Some(None),
            None => None,
        };
        if let Some(ca) = completed_at {
            self.conn.execute(
                "UPDATE todos SET title = COALESCE(?1, title), notes = COALESCE(?2, notes), priority = COALESCE(?3, priority), completed_at = ?4, updated_at = ?5 WHERE todo_id = ?6",
                params![title, notes, priority, ca, now, todo_id],
            )?;
        } else {
            self.conn.execute(
                "UPDATE todos SET title = COALESCE(?1, title), notes = COALESCE(?2, notes), priority = COALESCE(?3, priority), updated_at = ?4 WHERE todo_id = ?5",
                params![title, notes, priority, now, todo_id],
            )?;
        }
        self.conn
            .query_row(
                "SELECT todo_id, title, notes, priority, project_id, due_date, thread_id, delegation_base_turn_id, linked_at, completed_at, created_at, updated_at, owner_client_id FROM todos WHERE todo_id = ?1",
                params![todo_id],
                |r| {
                    Ok(json!({
                        "id": r.get::<_, String>(0)?,
                        "title": r.get::<_, String>(1)?,
                        "notes": r.get::<_, String>(2)?,
                        "priority": r.get::<_, String>(3)?,
                        "projectId": r.get::<_, Option<String>>(4)?,
                        "dueDate": r.get::<_, Option<String>>(5)?,
                        "threadId": r.get::<_, Option<String>>(6)?,
                        "delegationBaseTurnId": r.get::<_, Option<String>>(7)?,
                        "linkedAt": r.get::<_, Option<String>>(8)?,
                        "completedAt": r.get::<_, Option<String>>(9)?,
                        "createdAt": r.get::<_, String>(10)?,
                        "updatedAt": r.get::<_, String>(11)?,
                        "ownerClientId": r.get::<_, Option<String>>(12)?,
                    }))
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn delete_todo(&self, todo_id: &str) -> Result<bool, SqliteStoreError> {
        let changed = self.conn.execute("DELETE FROM todos WHERE todo_id = ?1", params![todo_id])?;
        Ok(changed > 0)
    }

    // -----------------------------------------------------------------------
    // Automations
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn create_automation(
        &self,
        automation_id: &str,
        project_id: &str,
        name: &str,
        prompt: &str,
        schedule_json: &str,
        enabled: bool,
        model_selection_json: &str,
        runtime_mode: &str,
        interaction_mode: &str,
        worktree_mode: &str,
        mode: &str,
        target_thread_id: Option<&str>,
    ) -> Result<Value, SqliteStoreError> {
        let now = now_iso();
        self.conn.execute(
            "INSERT INTO automation_definitions (
               automation_id, project_id, name, prompt, schedule_json, enabled, model_selection_json,
               runtime_mode, interaction_mode, worktree_mode, mode, target_thread_id, stop_on_error,
               minimum_interval_seconds, retry_policy_json, misfire_policy, acknowledged_risks_json,
               iteration_count, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1, 60, '{}', 'skip', '[]', 0, ?13, ?13)",
            params![
                automation_id,
                project_id,
                name,
                prompt,
                schedule_json,
                if enabled { 1 } else { 0 },
                model_selection_json,
                runtime_mode,
                interaction_mode,
                worktree_mode,
                mode,
                target_thread_id,
                now
            ],
        )?;
        Ok(json!({
            "id": automation_id,
            "projectId": project_id,
            "name": name,
            "prompt": prompt,
            "schedule": serde_json::from_str::<Value>(schedule_json).unwrap_or_else(|_| json!({})),
            "enabled": enabled,
            "modelSelection": serde_json::from_str::<Value>(model_selection_json).unwrap_or_else(|_| json!({})),
            "runtimeMode": runtime_mode,
            "interactionMode": interaction_mode,
            "worktreeMode": worktree_mode,
            "mode": mode,
            "targetThreadId": target_thread_id,
            "iterationCount": 0,
            "createdAt": now,
            "updatedAt": now,
        }))
    }

    pub fn list_automations_json(&self) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT automation_id, project_id, name, prompt, schedule_json, enabled, model_selection_json, runtime_mode, interaction_mode, worktree_mode, mode, target_thread_id, iteration_count, created_at, updated_at, next_run_at
             FROM automation_definitions WHERE archived_at IS NULL ORDER BY created_at DESC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "projectId": r.get::<_, String>(1)?,
                    "sourceThreadId": Value::Null,
                    "name": r.get::<_, String>(2)?,
                    "prompt": r.get::<_, String>(3)?,
                    "schedule": serde_json::from_str::<Value>(&r.get::<_, String>(4)?).unwrap_or_else(|_| json!({ "type": "manual" })),
                    "enabled": r.get::<_, i64>(5)? != 0,
                    "modelSelection": serde_json::from_str::<Value>(&r.get::<_, String>(6)?).unwrap_or_else(|_| json!({})),
                    "runtimeMode": r.get::<_, String>(7)?,
                    "interactionMode": r.get::<_, String>(8)?,
                    "worktreeMode": r.get::<_, String>(9)?,
                    "mode": r.get::<_, String>(10)?,
                    "targetThreadId": r.get::<_, Option<String>>(11)?,
                    "maxIterations": Value::Null,
                    "minimumIntervalSeconds": 60,
                    "maxRuntimeSeconds": Value::Null,
                    "retryPolicy": { "type": "none" },
                    "misfirePolicy": "coalesce",
                    "acknowledgedRisks": [],
                    "iterationCount": r.get::<_, i64>(12)?,
                    "createdAt": r.get::<_, String>(13)?,
                    "updatedAt": r.get::<_, String>(14)?,
                    "archivedAt": Value::Null,
                    "nextRunAt": r.get::<_, Option<String>>(15)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn delete_automation(&self, automation_id: &str) -> Result<bool, SqliteStoreError> {
        self.conn.execute("DELETE FROM automation_runs WHERE automation_id = ?1", params![automation_id])?;
        self.conn.execute("DELETE FROM automation_memory WHERE automation_id = ?1", params![automation_id])?;
        let changed = self.conn.execute("DELETE FROM automation_definitions WHERE automation_id = ?1", params![automation_id])?;
        Ok(changed > 0)
    }

    pub fn get_automation_memory(&self, automation_id: &str) -> Result<Option<String>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT content FROM automation_memory WHERE automation_id = ?1",
                params![automation_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    // -----------------------------------------------------------------------
    // Ledger (Tamper-evident SHA-256 hash chain)
    // -----------------------------------------------------------------------

    pub fn append_ledger_event(
        &self,
        kind: &str,
        actor: &str,
        flow_id: Option<&str>,
        node_id: Option<&str>,
        payload_json: &str,
    ) -> Result<i64, SqliteStoreError> {
        let prev_hash: String = self
            .conn
            .query_row(
                "SELECT hash FROM ledger_events ORDER BY seq DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or_else(|| "0".repeat(64));
        let ts = now_iso();
        let hash = sha256_hex(&format!("{prev_hash}|{ts}|{kind}|{actor}|{payload_json}"));
        let sig = sha256_hex(&format!("saint-sig|{hash}"));
        self.conn.execute(
            "INSERT INTO ledger_events (ts, kind, actor, flow_id, node_id, payload_json, prev_hash, hash, sig)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![ts, kind, actor, flow_id, node_id, payload_json, prev_hash, hash, sig],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn verify_ledger(&self) -> Result<(bool, usize, Option<i64>), SqliteStoreError> {
        let total: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM ledger_events", [], |r| r.get(0))?;
        let mut stmt = self.conn.prepare(
            "SELECT seq, ts, kind, actor, flow_id, node_id, payload_json, prev_hash, hash
             FROM ledger_events ORDER BY seq ASC",
        )?;
        let mut expected_prev = "0".repeat(64);
        let mut count = 0usize;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
            ))
        })?;
        for row in rows {
            let (seq, ts, kind, actor, flow_id, node_id, payload_json, prev_hash, hash) = row?;
            if prev_hash != expected_prev {
                return Ok((false, usize::try_from(total).unwrap_or(count), Some(seq)));
            }
            let recomputed_rust =
                sha256_hex(&format!("{prev_hash}|{ts}|{kind}|{actor}|{payload_json}"));
            let matches_rust = recomputed_rust == hash;
            let matches_ts = if matches_rust {
                true
            } else {
                let payload_val =
                    serde_json::from_str::<Value>(&payload_json).unwrap_or(Value::Null);
                let body = canonical_json(&json!({
                    "ts": ts,
                    "kind": kind,
                    "actor": actor,
                    "flowId": flow_id,
                    "nodeId": node_id,
                    "payload": payload_val,
                }));
                sha256_hex(&format!("{prev_hash}\n{body}")) == hash
            };
            if !matches_ts {
                return Ok((false, usize::try_from(total).unwrap_or(count), Some(seq)));
            }
            expected_prev = hash;
            count += 1;
        }
        Ok((true, count, None))
    }

    pub fn list_ledger_events(&self, flow_id: &str, after_seq: i64) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, ts, kind, actor, flow_id, node_id, payload_json, prev_hash, hash, sig
             FROM ledger_events WHERE flow_id = ?1 AND seq > ?2 ORDER BY seq ASC",
        )?;
        let rows = stmt
            .query_map(params![flow_id, after_seq], |r| {
                Ok(json!({
                    "seq": r.get::<_, i64>(0)?,
                    "ts": r.get::<_, String>(1)?,
                    "kind": r.get::<_, String>(2)?,
                    "actor": r.get::<_, String>(3)?,
                    "flowId": r.get::<_, Option<String>>(4)?,
                    "nodeId": r.get::<_, Option<String>>(5)?,
                    "payload": serde_json::from_str::<Value>(&r.get::<_, String>(6)?).unwrap_or(Value::Null),
                    "prevHash": r.get::<_, String>(7)?,
                    "hash": r.get::<_, String>(8)?,
                    "sig": r.get::<_, String>(9)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // -----------------------------------------------------------------------
    // Flows / Economy / SAP / Cyber Security / Project Agents / External MCP
    // -----------------------------------------------------------------------

    pub fn list_flow_runs_json(&self) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT flow_id, project_id, status, revision, record_json, created_at, updated_at FROM flow_runs ORDER BY created_at DESC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let record: Value = serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_else(|_| json!({}));
                Ok(record)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn upsert_flow_run(&self, flow_id: &str, project_id: &str, status: &str, revision: i64, record_json: &str) -> Result<(), SqliteStoreError> {
        let now = now_iso();
        self.conn.execute(
            "INSERT INTO flow_runs (flow_id, project_id, status, revision, record_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
             ON CONFLICT(flow_id) DO UPDATE SET status = excluded.status, revision = excluded.revision, record_json = excluded.record_json, updated_at = excluded.updated_at",
            params![flow_id, project_id, status, revision, record_json, now],
        )?;
        Ok(())
    }

    pub fn list_sap_messages(&self, flow_id: &str) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT record_json FROM sap_messages WHERE flow_id = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt
            .query_map(params![flow_id], |r| {
                Ok(serde_json::from_str::<Value>(&r.get::<_, String>(0)?).unwrap_or_else(|_| json!({})))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn latest_cyber_assessment(&self, project_id: &str) -> Result<Option<Value>, SqliteStoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT assessment_id, project_id, flow_id, verdict, threshold, inventory_json, categories_json, error, started_at, finished_at, steps_json
                 FROM cyber_security_assessments WHERE project_id = ?1 ORDER BY started_at DESC LIMIT 1",
                params![project_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, Option<String>>(10)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            assessment_id,
            pid,
            flow_id,
            verdict,
            threshold,
            inventory_json,
            categories_json,
            error,
            started_at,
            finished_at,
            steps_json,
        )) = row
        else {
            return Ok(None);
        };
        let mut critical = 0i64;
        let mut high = 0i64;
        let mut medium = 0i64;
        let mut low = 0i64;
        let mut stmt = self.conn.prepare(
            "SELECT severity, COUNT(*) FROM cyber_security_findings
             WHERE assessment_id = ?1 AND status != 'resolved'
             GROUP BY severity",
        )?;
        let count_rows = stmt.query_map(params![assessment_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        for pair in count_rows {
            let (sev, n) = pair?;
            match sev.as_str() {
                "critical" => critical = n,
                "high" => high = n,
                "medium" => medium = n,
                "low" => low = n,
                _ => {}
            }
        }
        let raw_inv: Value = serde_json::from_str(&inventory_json).unwrap_or_else(|_| json!({}));
        let inventory = json!({
            "languages": raw_inv.get("languages").cloned().unwrap_or_else(|| json!([])),
            "frameworks": raw_inv.get("frameworks").cloned().unwrap_or_else(|| json!([])),
            "surfaces": raw_inv.get("surfaces").cloned().unwrap_or_else(|| json!([])),
            "manifests": raw_inv.get("manifests").cloned().unwrap_or_else(|| json!([])),
        });
        let steps = steps_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .unwrap_or(Value::Null);
        Ok(Some(json!({
            "id": assessment_id,
            "projectId": pid,
            "flowId": flow_id,
            "verdict": verdict,
            "threshold": threshold,
            "inventory": inventory,
            "categories": serde_json::from_str::<Value>(&categories_json).unwrap_or_else(|_| json!([])),
            "steps": steps,
            "counts": { "critical": critical, "high": high, "medium": medium, "low": low },
            "error": error,
            "startedAt": started_at,
            "finishedAt": finished_at,
        })))
    }

    pub fn list_cyber_findings(&self, project_id: &str) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT finding_id, project_id, assessment_id, title, severity, category, file, line, detail, fix, status, source, fix_thread_id, created_at, updated_at
             FROM cyber_security_findings WHERE project_id = ?1 ORDER BY created_at DESC",
        )?;
        let rows = stmt
            .query_map(params![project_id], |r| {
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "projectId": r.get::<_, String>(1)?,
                    "assessmentId": r.get::<_, String>(2)?,
                    "title": r.get::<_, String>(3)?,
                    "severity": r.get::<_, String>(4)?,
                    "category": r.get::<_, String>(5)?,
                    "file": r.get::<_, Option<String>>(6)?,
                    "line": r.get::<_, Option<i64>>(7)?,
                    "detail": r.get::<_, String>(8)?,
                    "fix": r.get::<_, String>(9)?,
                    "status": r.get::<_, String>(10)?,
                    "source": r.get::<_, String>(11)?,
                    "fixThreadId": r.get::<_, Option<String>>(12)?,
                    "createdAt": r.get::<_, String>(13)?,
                    "updatedAt": r.get::<_, String>(14)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_project_agent_summaries(&self) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT project_id, coordinator_thread_id, coordinator_name, coordinator_model_selection_json, enabled, revision, goal, paused_at, archived_at, created_at, updated_at
             FROM project_agent_configs WHERE archived_at IS NULL ORDER BY created_at DESC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let enabled = r.get::<_, i64>(4)? != 0;
                let goal = r.get::<_, Option<String>>(6)?;
                let paused_at = r.get::<_, Option<String>>(7)?;
                let archived_at = r.get::<_, Option<String>>(8)?;
                Ok(json!({
                    "projectId": r.get::<_, String>(0)?,
                    "configured": true,
                    "coordinatorThreadId": r.get::<_, String>(1)?,
                    "coordinatorName": r.get::<_, String>(2)?,
                    "coordinatorIcon": Value::Null,
                    "coordinatorColor": Value::Null,
                    "coordinatorStatus": if !enabled { "stopped" } else if paused_at.is_some() { "paused" } else { "idle" },
                    "pausedAt": paused_at,
                    "archivedAt": archived_at,
                    "revision": r.get::<_, i64>(5)?,
                    "hasGoal": goal.as_deref().is_some_and(|g| !g.trim().is_empty()),
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn upsert_project_agent_config(
        &self,
        project_id: &str,
        coordinator_thread_id: &str,
        coordinator_name: &str,
        coordinator_model_selection_json: &str,
        worker_routing_json: Option<&str>,
        goal: Option<&str>,
    ) -> Result<i64, SqliteStoreError> {
        let now = now_iso();
        let next_rev: i64 = self
            .conn
            .query_row(
                "SELECT revision FROM project_agent_configs WHERE project_id = ?1",
                params![project_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0)
            + 1;
        self.conn.execute(
            "INSERT INTO project_agent_configs (
               project_id, coordinator_thread_id, coordinator_name, coordinator_model_selection_json,
               worker_routing_json, limits_json, capture_enabled, enabled, revision, created_at, updated_at, goal
             ) VALUES (?1, ?2, ?3, ?4, ?5, '{}', 1, 1, ?6, ?7, ?7, ?8)
             ON CONFLICT(project_id) DO UPDATE SET
               coordinator_name = excluded.coordinator_name,
               coordinator_model_selection_json = excluded.coordinator_model_selection_json,
               worker_routing_json = excluded.worker_routing_json,
               revision = excluded.revision,
               updated_at = excluded.updated_at,
               goal = COALESCE(excluded.goal, project_agent_configs.goal),
               archived_at = NULL",
            params![
                project_id,
                coordinator_thread_id,
                coordinator_name,
                coordinator_model_selection_json,
                worker_routing_json,
                next_rev,
                now,
                goal
            ],
        )?;
        Ok(next_rev)
    }

    pub fn get_project_agent_config(&self, project_id: &str) -> Result<Option<Value>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT project_id, coordinator_thread_id, coordinator_name, coordinator_model_selection_json, enabled, revision, goal, created_at, updated_at
                 FROM project_agent_configs WHERE project_id = ?1 AND archived_at IS NULL",
                params![project_id],
                |r| {
                    let goal = r.get::<_, Option<String>>(6)?;
                    let mut obj = serde_json::Map::new();
                    obj.insert("projectId".into(), json!(r.get::<_, String>(0)?));
                    obj.insert("coordinatorThreadId".into(), json!(r.get::<_, String>(1)?));
                    obj.insert("coordinatorName".into(), json!(r.get::<_, String>(2)?));
                    obj.insert(
                        "coordinatorModelSelection".into(),
                        serde_json::from_str::<Value>(&r.get::<_, String>(3)?).unwrap_or_else(|_| json!({})),
                    );
                    obj.insert(
                        "limits".into(),
                        json!({
                            "maxConcurrentWorkers": 4,
                            "maxNewWorkersPerTurn": 2,
                            "maxWorkerCreationsPerGoal": 12,
                            "maxAutomaticContinuationsPerGoal": 5,
                            "maxRepairRoundsPerTask": 2,
                        }),
                    );
                    obj.insert("captureEnabled".into(), json!(true));
                    obj.insert("enabled".into(), json!(r.get::<_, i64>(4)? != 0));
                    obj.insert("automationId".into(), Value::Null);
                    obj.insert("revision".into(), json!(r.get::<_, i64>(5)?));
                    obj.insert("createdAt".into(), json!(r.get::<_, String>(7)?));
                    obj.insert("updatedAt".into(), json!(r.get::<_, String>(8)?));
                    obj.insert("disabledAt".into(), Value::Null);
                    if let Some(g) = goal.filter(|s| !s.is_empty()) {
                        obj.insert("goal".into(), json!(g));
                    }
                    Ok(Value::Object(obj))
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn delete_project_agent_config(&self, project_id: &str) -> Result<bool, SqliteStoreError> {
        let changed = self.conn.execute(
            "DELETE FROM project_agent_configs WHERE project_id = ?1",
            params![project_id],
        )?;
        Ok(changed > 0)
    }

    pub fn update_flow_run_status(
        &self,
        flow_id: &str,
        status: &str,
        now: &str,
    ) -> Result<bool, SqliteStoreError> {
        let existing: Option<(i64, String)> = self
            .conn
            .query_row(
                "SELECT revision, record_json FROM flow_runs WHERE flow_id = ?1",
                params![flow_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((revision, raw_json)) = existing else {
            return Ok(false);
        };
        let next_revision = revision + 1;
        let mut record: Value = serde_json::from_str(&raw_json).unwrap_or_else(|_| json!({}));
        if let Some(obj) = record.as_object_mut() {
            obj.insert("status".into(), Value::String(status.to_string()));
            obj.insert("revision".into(), json!(next_revision));
            obj.insert("updatedAt".into(), Value::String(now.to_string()));
        }
        let updated_json = serde_json::to_string(&record).unwrap_or(raw_json);
        let changed = self.conn.execute(
            "UPDATE flow_runs SET status = ?1, revision = ?2, record_json = ?3, updated_at = ?4 WHERE flow_id = ?5",
            params![status, next_revision, updated_json, now, flow_id],
        )?;
        Ok(changed > 0)
    }

    pub fn kill_all_flow_runs(&self, now: &str) -> Result<usize, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT flow_id FROM flow_runs WHERE status IN ('running', 'paused')",
        )?;
        let ids = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut count = 0usize;
        for id in ids {
            if self.update_flow_run_status(&id, "cancelled", now)? {
                count += 1;
            }
        }
        Ok(count)
    }

    pub fn update_cyber_security_finding_status(
        &self,
        project_id: &str,
        finding_id: &str,
        status: &str,
        fix_thread_id: Option<&str>,
    ) -> Result<Option<Value>, SqliteStoreError> {
        let now = now_iso();
        let changed = self.conn.execute(
            "UPDATE cyber_security_findings
             SET status = ?1, fix_thread_id = COALESCE(?2, fix_thread_id), updated_at = ?3
             WHERE finding_id = ?4 AND project_id = ?5",
            params![status, fix_thread_id, now, finding_id, project_id],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        self.conn
            .query_row(
                "SELECT finding_id, project_id, assessment_id, title, severity, category, file, line, detail, fix, status, source, fix_thread_id, created_at, updated_at
                 FROM cyber_security_findings WHERE finding_id = ?1 AND project_id = ?2",
                params![finding_id, project_id],
                |r| {
                    Ok(json!({
                        "id": r.get::<_, String>(0)?,
                        "projectId": r.get::<_, String>(1)?,
                        "assessmentId": r.get::<_, String>(2)?,
                        "title": r.get::<_, String>(3)?,
                        "severity": r.get::<_, String>(4)?,
                        "category": r.get::<_, String>(5)?,
                        "file": r.get::<_, Option<String>>(6)?,
                        "line": r.get::<_, Option<i64>>(7)?,
                        "detail": r.get::<_, String>(8)?,
                        "fix": r.get::<_, String>(9)?,
                        "status": r.get::<_, String>(10)?,
                        "source": r.get::<_, String>(11)?,
                        "fixThreadId": r.get::<_, Option<String>>(12)?,
                        "createdAt": r.get::<_, String>(13)?,
                        "updatedAt": r.get::<_, String>(14)?,
                    }))
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn update_automation_fields(
        &self,
        automation_id: &str,
        name: Option<&str>,
        prompt: Option<&str>,
        enabled: Option<bool>,
        model_selection_json: Option<&str>,
    ) -> Result<bool, SqliteStoreError> {
        let now = now_iso();
        let enabled_int = enabled.map(|b| if b { 1 } else { 0 });
        let changed = self.conn.execute(
            "UPDATE automation_definitions SET
               name = COALESCE(?1, name),
               prompt = COALESCE(?2, prompt),
               enabled = COALESCE(?3, enabled),
               model_selection_json = COALESCE(?4, model_selection_json),
               updated_at = ?5
             WHERE automation_id = ?6",
            params![name, prompt, enabled_int, model_selection_json, now, automation_id],
        )?;
        Ok(changed > 0)
    }

    pub fn insert_cyber_assessment(
        &self,
        assessment_id: &str,
        project_id: &str,
        verdict: &str,
        threshold: &str,
        inventory_json: &str,
        categories_json: &str,
    ) -> Result<(), SqliteStoreError> {
        let now = now_iso();
        self.conn.execute(
            "INSERT INTO cyber_security_assessments (assessment_id, project_id, verdict, threshold, inventory_json, categories_json, started_at, finished_at, ingested)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, 1)",
            params![assessment_id, project_id, verdict, threshold, inventory_json, categories_json, now],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_cyber_finding(
        &self,
        finding_id: &str,
        project_id: &str,
        assessment_id: &str,
        title: &str,
        severity: &str,
        category: &str,
        file: Option<&str>,
        line: Option<i64>,
        detail: &str,
        fix: &str,
    ) -> Result<(), SqliteStoreError> {
        let now = now_iso();
        self.conn.execute(
            "INSERT INTO cyber_security_findings (finding_id, project_id, assessment_id, title, severity, category, file, line, detail, fix, status, source, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'open', 'scanner', ?11, ?11)",
            params![finding_id, project_id, assessment_id, title, severity, category, file, line, detail, fix, now],
        )?;
        Ok(())
    }

    pub fn list_external_mcp_integrations(&self) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT integration_id, name, client_kind, capabilities_json, created_at, expires_at, last_used_at, paired_at, revoked_at, rate_limit_per_minute, concurrency_limit, project_scope
             FROM external_mcp_integrations ORDER BY created_at DESC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "name": r.get::<_, String>(1)?,
                    "clientKind": r.get::<_, String>(2)?,
                    "capabilities": serde_json::from_str::<Value>(&r.get::<_, String>(3)?).unwrap_or_else(|_| json!([])),
                    "createdAt": r.get::<_, String>(4)?,
                    "expiresAt": r.get::<_, String>(5)?,
                    "lastUsedAt": r.get::<_, Option<String>>(6)?,
                    "pairedAt": r.get::<_, Option<String>>(7)?,
                    "revokedAt": r.get::<_, Option<String>>(8)?,
                    "rateLimitPerMinute": r.get::<_, i64>(9)?,
                    "concurrencyLimit": r.get::<_, i64>(10)?,
                    "projectScope": r.get::<_, String>(11)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}
