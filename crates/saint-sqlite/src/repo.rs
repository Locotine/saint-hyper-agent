//! Full native SQLite CRUD repositories backing Saint's standalone Rust server.

#![allow(clippy::too_many_arguments)]

use chrono::Utc;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::{SqliteStore, SqliteStoreError};

pub(crate) fn flow_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let raw = row.get::<_, String>(0)?;
    serde_json::from_str::<serde_json::Map<String, Value>>(&raw)
        .map(Value::Object)
        .map_err(|error| rusqlite::Error::FromSqlConversionFailure(
            0, rusqlite::types::Type::Text, Box::new(error),
        ))
}

/// `projection_threads` columns [`SqliteStore::patch_thread_columns`] may write.
pub const THREAD_METADATA_PATCH_COLUMNS: &[&str] = &[
    "env_mode",
    "associated_worktree_path",
    "associated_worktree_branch",
    "associated_worktree_ref",
    "create_branch_flow_completed",
    "last_known_pr_json",
    "handoff_json",
    "sidechat_source_thread_id",
    "sidechat_context_json",
    "sidechat_last_activity_at",
    "sidechat_expired_at",
    "settled_at",
    "snoozed_until",
    "snooze_reminder_at",
    "goal_started_at",
    "goal_paused_at",
    "goal_achievements_json",
    "pinned_messages_json",
    "claude_cache_review_json",
];

pub(crate) fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Gives quoted replies the id that messages need. The composer sends them without one, and a
/// client refuses the whole conversation over a single message that lacks it.
pub fn with_selection_ids(attachments: &mut Value, message_id: &str) {
    for (index, item) in attachments.as_array_mut().into_iter().flatten().enumerate() {
        if item["type"] == "assistant-selection" && !item["id"].is_string() {
            let digest = sha256_hex(&format!("{message_id}:{index}"));
            item["id"] = json!(format!("selection-{}", &digest[..32]));
        }
    }
}

pub(crate) fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

pub(crate) fn canonical_json(value: &Value) -> String {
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

pub type FlowThreadUsage = (String, Option<i64>, i64, i64);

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

    pub fn revoke_other_auth_sessions(
        &self,
        keep_session_id: &str,
    ) -> Result<usize, SqliteStoreError> {
        let changed = self.conn.execute(
            "UPDATE auth_sessions SET revoked_at = ?1 WHERE session_id != ?2 AND revoked_at IS NULL",
            params![now_iso(), keep_session_id],
        )?;
        Ok(changed)
    }

    pub fn touch_auth_session_connected(
        &self,
        session_id: &str,
        now: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE auth_sessions SET last_connected_at = ?1 WHERE session_id = ?2 AND revoked_at IS NULL",
            params![now, session_id],
        )?;
        Ok(())
    }

    pub fn list_active_auth_sessions(
        &self,
        now: &str,
    ) -> Result<Vec<AuthSessionRow>, SqliteStoreError> {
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
        self.upsert_project_with_folders(
            project_id,
            kind,
            title,
            workspace_root,
            default_model_selection_json,
            scripts_json,
            is_pinned,
            space_id,
            created_at,
            updated_at,
            None,
        )
    }

    pub fn upsert_project_with_folders(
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
        folders_json: Option<&str>,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "INSERT INTO projection_projects (project_id, kind, title, workspace_root, scripts_json, created_at, updated_at, deleted_at, default_model_selection_json, is_pinned, space_id, additional_folders_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?9, ?10, COALESCE(?11, '[]'))
             ON CONFLICT(project_id) DO UPDATE SET
               additional_folders_json = COALESCE(?11, projection_projects.additional_folders_json),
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
                space_id,
                folders_json
            ],
        )?;
        Ok(())
    }

    pub fn find_project_by_workspace_root(
        &self,
        workspace_root: &str,
    ) -> Result<Option<String>, SqliteStoreError> {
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
                "SELECT project_id, kind, title, workspace_root, scripts_json, created_at, updated_at, default_model_selection_json, is_pinned, space_id, additional_folders_json, owner_client_id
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
                        "ownerClientId": r.get::<_, Option<String>>(11)?,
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
            "SELECT project_id, kind, title, workspace_root, scripts_json, created_at, updated_at, default_model_selection_json, is_pinned, space_id, additional_folders_json, owner_client_id
             FROM projection_projects WHERE deleted_at IS NULL ORDER BY is_pinned DESC, created_at ASC, project_id ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let scripts: Value =
                    serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_else(|_| json!([]));
                let default_model: Value = r
                    .get::<_, Option<String>>(7)?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or(Value::Null);
                let additional_folders: Value =
                    serde_json::from_str(&r.get::<_, String>(10)?).unwrap_or_else(|_| json!([]));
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
                    "ownerClientId": r.get::<_, Option<String>>(11)?,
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

    pub fn update_project_meta(
        &self,
        project_id: &str,
        title: Option<&str>,
        workspace_root: Option<&str>,
        kind: Option<&str>,
        default_model_selection_json: Option<Option<&str>>,
        scripts_json: Option<&str>,
        is_pinned: Option<bool>,
        space_id: Option<Option<&str>>,
        updated_at: &str,
    ) -> Result<bool, SqliteStoreError> {
        let mut changed = self.conn.execute(
            "UPDATE projection_projects SET
               title = COALESCE(?1, title),
               workspace_root = COALESCE(?2, workspace_root),
               kind = COALESCE(?3, kind),
               scripts_json = COALESCE(?4, scripts_json),
               is_pinned = COALESCE(?5, is_pinned),
               updated_at = ?6
             WHERE project_id = ?7 AND deleted_at IS NULL",
            params![
                title,
                workspace_root,
                kind,
                scripts_json,
                is_pinned.map(|b| if b { 1 } else { 0 }),
                updated_at,
                project_id
            ],
        )?;
        if let Some(dms) = default_model_selection_json {
            changed += self.conn.execute(
                "UPDATE projection_projects SET default_model_selection_json = ?1, updated_at = ?2 WHERE project_id = ?3 AND deleted_at IS NULL",
                params![dms, updated_at, project_id],
            )?;
        }
        if let Some(sid) = space_id {
            changed += self.conn.execute(
                "UPDATE projection_projects SET space_id = ?1, updated_at = ?2 WHERE project_id = ?3 AND deleted_at IS NULL",
                params![sid, updated_at, project_id],
            )?;
        }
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
               branch = excluded.branch,
               worktree_path = excluded.worktree_path,
               updated_at = excluded.updated_at,
               runtime_mode = excluded.runtime_mode,
               interaction_mode = excluded.interaction_mode,
               model_selection_json = excluded.model_selection_json,
               env_mode = excluded.env_mode,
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
        self.update_thread_meta_patch(
            thread_id,
            title,
            model_selection_json,
            branch.map(Some),
            worktree_path.map(Some),
            None,
            None,
            None,
            None,
            None,
            None,
            updated_at,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_thread_meta_patch(
        &self,
        thread_id: &str,
        title: Option<&str>,
        model_selection_json: Option<&str>,
        branch: Option<Option<&str>>,
        worktree_path: Option<Option<&str>>,
        working_directory: Option<Option<&str>>,
        is_pinned: Option<bool>,
        snoozed_until: Option<Option<&str>>,
        settled_at: Option<Option<&str>>,
        notes: Option<Option<&str>>,
        goal: Option<Option<&str>>,
        updated_at: &str,
    ) -> Result<bool, SqliteStoreError> {
        let mut changed = self.conn.execute(
            "UPDATE projection_threads SET
               title = COALESCE(?1, title),
               model_selection_json = COALESCE(?2, model_selection_json),
               is_pinned = COALESCE(?3, is_pinned),
               updated_at = ?4
             WHERE thread_id = ?5 AND deleted_at IS NULL",
            params![
                title,
                model_selection_json,
                is_pinned.map(|b| if b { 1 } else { 0 }),
                updated_at,
                thread_id
            ],
        )?;
        if let Some(b) = branch {
            changed += self.conn.execute(
                "UPDATE projection_threads SET branch = ?1, updated_at = ?2 WHERE thread_id = ?3 AND deleted_at IS NULL",
                params![b, updated_at, thread_id],
            )?;
        }
        if let Some(w) = worktree_path {
            changed += self.conn.execute(
                "UPDATE projection_threads SET worktree_path = ?1, updated_at = ?2 WHERE thread_id = ?3 AND deleted_at IS NULL",
                params![w, updated_at, thread_id],
            )?;
        }
        if let Some(wd) = working_directory {
            changed += self.conn.execute(
                "UPDATE projection_threads SET working_directory = ?1, updated_at = ?2 WHERE thread_id = ?3 AND deleted_at IS NULL",
                params![wd, updated_at, thread_id],
            )?;
        }
        if let Some(su) = snoozed_until {
            changed += self.conn.execute(
                "UPDATE projection_threads SET snoozed_until = ?1, updated_at = ?2 WHERE thread_id = ?3 AND deleted_at IS NULL",
                params![su, updated_at, thread_id],
            )?;
        }
        if let Some(sa) = settled_at {
            changed += self.conn.execute(
                "UPDATE projection_threads SET settled_at = ?1, updated_at = ?2 WHERE thread_id = ?3 AND deleted_at IS NULL",
                params![sa, updated_at, thread_id],
            )?;
        }
        if let Some(n) = notes {
            changed += self.conn.execute(
                "UPDATE projection_threads SET notes = ?1, updated_at = ?2 WHERE thread_id = ?3 AND deleted_at IS NULL",
                params![n, updated_at, thread_id],
            )?;
        }
        if let Some(g) = goal {
            changed += self.conn.execute(
                "UPDATE projection_threads SET goal = ?1, updated_at = ?2 WHERE thread_id = ?3 AND deleted_at IS NULL",
                params![g, updated_at, thread_id],
            )?;
        }
        Ok(changed > 0)
    }

    pub fn update_thread_runtime_mode(
        &self,
        thread_id: &str,
        runtime_mode: &str,
        updated_at: &str,
    ) -> Result<bool, SqliteStoreError> {
        let changed = self.conn.execute(
            "UPDATE projection_threads SET runtime_mode = ?1, updated_at = ?2 WHERE thread_id = ?3 AND deleted_at IS NULL",
            params![runtime_mode, updated_at, thread_id],
        )?;
        Ok(changed > 0)
    }

    pub fn update_thread_interaction_mode(
        &self,
        thread_id: &str,
        interaction_mode: &str,
        updated_at: &str,
    ) -> Result<bool, SqliteStoreError> {
        let changed = self.conn.execute(
            "UPDATE projection_threads SET interaction_mode = ?1, updated_at = ?2 WHERE thread_id = ?3 AND deleted_at IS NULL",
            params![interaction_mode, updated_at, thread_id],
        )?;
        Ok(changed > 0)
    }

    pub fn update_thread_latest_turn(
        &self,
        thread_id: &str,
        latest_turn_id: Option<&str>,
        updated_at: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE projection_threads SET latest_turn_id = ?1, updated_at = ?2 WHERE thread_id = ?3",
            params![latest_turn_id, updated_at, thread_id],
        )?;
        Ok(())
    }

    pub fn update_thread_last_message_at(
        &self,
        thread_id: &str,
        at: &str,
        is_human: bool,
    ) -> Result<(), SqliteStoreError> {
        if is_human {
            self.conn.execute(
                "UPDATE projection_threads SET latest_user_message_at = ?1, latest_human_message_at = ?1, updated_at = ?1 WHERE thread_id = ?2",
                params![at, thread_id],
            )?;
        } else {
            self.conn.execute(
                "UPDATE projection_threads SET latest_user_message_at = ?1, updated_at = ?1 WHERE thread_id = ?2",
                params![at, thread_id],
            )?;
        }
        Ok(())
    }

    pub fn update_thread_pinned_messages(
        &self,
        thread_id: &str,
        pinned_messages_json: &str,
        updated_at: &str,
    ) -> Result<bool, SqliteStoreError> {
        let changed = self.conn.execute(
            "UPDATE projection_threads SET pinned_messages_json = ?1, updated_at = ?2 WHERE thread_id = ?3 AND deleted_at IS NULL",
            params![pinned_messages_json, updated_at, thread_id],
        )?;
        Ok(changed > 0)
    }

    pub fn set_thread_archived(
        &self,
        thread_id: &str,
        archived: bool,
    ) -> Result<bool, SqliteStoreError> {
        let now = now_iso();
        self.set_thread_archived_at(thread_id, archived, &now)
    }

    /// Archives (or restores) a thread at `at`, the time its event records.
    pub fn set_thread_archived_at(
        &self,
        thread_id: &str,
        archived: bool,
        at: &str,
    ) -> Result<bool, SqliteStoreError> {
        let archived_at = if archived { Some(at) } else { None };
        let changed = self.conn.execute(
            "UPDATE projection_threads SET archived_at = ?1, updated_at = ?2 WHERE thread_id = ?3 AND deleted_at IS NULL",
            params![archived_at, at, thread_id],
        )?;
        Ok(changed > 0)
    }

    pub fn set_thread_pinned(
        &self,
        thread_id: &str,
        pinned: bool,
    ) -> Result<bool, SqliteStoreError> {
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

    pub fn upsert_thread_session(
        &self,
        thread_id: &str,
        status: &str,
        provider_name: Option<&str>,
        provider_instance_id: Option<&str>,
        runtime_mode: &str,
        active_turn_id: Option<&str>,
        last_error: Option<&str>,
        updated_at: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "INSERT INTO projection_thread_sessions (
               thread_id, status, provider_name, provider_instance_id, runtime_mode,
               active_turn_id, last_error, last_activity_at, last_progress_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?8)
             ON CONFLICT(thread_id) DO UPDATE SET
               status = excluded.status,
               provider_name = COALESCE(excluded.provider_name, projection_thread_sessions.provider_name),
               provider_instance_id = COALESCE(excluded.provider_instance_id, projection_thread_sessions.provider_instance_id),
               runtime_mode = excluded.runtime_mode,
               active_turn_id = excluded.active_turn_id,
               last_error = excluded.last_error,
               last_activity_at = excluded.updated_at,
               last_progress_at = excluded.updated_at,
               updated_at = excluded.updated_at",
            params![
                thread_id,
                status,
                provider_name,
                provider_instance_id,
                runtime_mode,
                active_turn_id,
                last_error,
                updated_at
            ],
        )?;
        // Same projection as the TypeScript `thread.session-set` / turn start: session
        // activity keeps an unexpired side chat's inactivity clock current (never backwards).
        self.conn.execute(
            "UPDATE projection_threads SET sidechat_last_activity_at = ?2
             WHERE thread_id = ?1 AND deleted_at IS NULL AND sidechat_expired_at IS NULL
               AND ((sidechat_source_thread_id IS NOT NULL AND sidechat_source_thread_id <> '')
                    OR sidechat_context_json IS NOT NULL)
               AND (sidechat_last_activity_at IS NULL
                    OR julianday(sidechat_last_activity_at) IS NULL
                    OR julianday(sidechat_last_activity_at) < julianday(?2))",
            params![thread_id, updated_at],
        )?;
        Ok(())
    }

    /// TypeScript `touchLastActivity`: moves the session's activity stamp (and, for an
    /// event that produced real work, its progress stamp) forward, never backwards.
    pub fn touch_thread_session_activity(
        &self,
        thread_id: &str,
        activity_at: &str,
        is_progress: bool,
    ) -> Result<(), SqliteStoreError> {
        let sql = if is_progress {
            "UPDATE projection_thread_sessions SET
               last_activity_at = MAX(COALESCE(last_activity_at, ?2), ?2),
               last_progress_at = MAX(COALESCE(last_progress_at, ?2), ?2)
             WHERE thread_id = ?1"
        } else {
            "UPDATE projection_thread_sessions SET
               last_activity_at = MAX(COALESCE(last_activity_at, ?2), ?2)
             WHERE thread_id = ?1"
        };
        self.conn.execute(sql, params![thread_id, activity_at])?;
        Ok(())
    }

    /// TypeScript `markToolStarted`: a tool call in flight counts as activity while it runs.
    pub fn mark_thread_tool_started(
        &self,
        thread_id: &str,
        item_id: &str,
        turn_id: Option<&str>,
        started_at: &str,
        started_event_id: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "INSERT OR IGNORE INTO projection_thread_active_tools (
               thread_id, item_id, turn_id, started_at, started_event_id
             ) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![thread_id, item_id, turn_id, started_at, started_event_id],
        )?;
        Ok(())
    }

    /// TypeScript `markToolFinished`.
    pub fn mark_thread_tool_finished(
        &self,
        thread_id: &str,
        item_id: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "DELETE FROM projection_thread_active_tools WHERE thread_id = ?1 AND item_id = ?2",
            params![thread_id, item_id],
        )?;
        Ok(())
    }

    /// TypeScript `clearActiveTools`: every row, or only rows of turns other than
    /// `except_turn_id`.
    pub fn clear_thread_active_tools(
        &self,
        thread_id: &str,
        except_turn_id: Option<&str>,
    ) -> Result<(), SqliteStoreError> {
        match except_turn_id {
            None => self.conn.execute(
                "DELETE FROM projection_thread_active_tools WHERE thread_id = ?1",
                params![thread_id],
            )?,
            Some(turn_id) => self.conn.execute(
                "DELETE FROM projection_thread_active_tools
                 WHERE thread_id = ?1 AND (turn_id IS NULL OR turn_id != ?2)",
                params![thread_id, turn_id],
            )?,
        };
        Ok(())
    }

    /// TypeScript `getToolInFlight`: `(item_id, turn_id, started_at)`, oldest first.
    pub fn list_thread_tools_in_flight(
        &self,
        thread_id: &str,
    ) -> Result<Vec<(String, Option<String>, String)>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT item_id, turn_id, started_at FROM projection_thread_active_tools
             WHERE thread_id = ?1 ORDER BY started_at ASC, item_id ASC",
        )?;
        let rows = stmt
            .query_map(params![thread_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_thread_session_json(
        &self,
        thread_id: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT thread_id, status, provider_name, provider_instance_id, runtime_mode, active_turn_id, last_error, last_activity_at, last_progress_at, updated_at
                 FROM projection_thread_sessions WHERE thread_id = ?1 LIMIT 1",
                params![thread_id],
                |r| {
                    let mut obj = json!({
                        "threadId": r.get::<_, String>(0)?,
                        "status": r.get::<_, String>(1)?,
                        "providerName": r.get::<_, Option<String>>(2)?,
                        "runtimeMode": r.get::<_, String>(4)?,
                        "activeTurnId": r.get::<_, Option<String>>(5)?,
                        "lastError": r.get::<_, Option<String>>(6)?,
                        "updatedAt": r.get::<_, String>(9)?,
                    });
                    if let Some(inst) = r.get::<_, Option<String>>(3)?.filter(|s| !s.trim().is_empty()) {
                        obj["providerInstanceId"] = Value::String(inst);
                    }
                    if let Some(la) = r.get::<_, Option<String>>(7)? {
                        obj["lastActivityAt"] = Value::String(la);
                    }
                    if let Some(lp) = r.get::<_, Option<String>>(8)? {
                        obj["lastProgressAt"] = Value::String(lp);
                    }
                    Ok(obj)
                },
            )
            .optional()
            .map_err(Into::into)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_projection_turn(
        &self,
        thread_id: &str,
        turn_id: &str,
        pending_message_id: Option<&str>,
        assistant_message_id: Option<&str>,
        state: &str,
        requested_at: &str,
        started_at: Option<&str>,
        completed_at: Option<&str>,
        checkpoint_turn_count: Option<i64>,
        checkpoint_ref: Option<&str>,
        checkpoint_status: Option<&str>,
        checkpoint_files_json: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "INSERT INTO projection_turns (
               thread_id, turn_id, pending_message_id, assistant_message_id, state,
               requested_at, started_at, completed_at, checkpoint_turn_count,
               checkpoint_ref, checkpoint_status, checkpoint_files_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(thread_id, turn_id) DO UPDATE SET
               assistant_message_id = COALESCE(excluded.assistant_message_id, projection_turns.assistant_message_id),
               state = excluded.state,
               started_at = COALESCE(projection_turns.started_at, excluded.started_at),
               completed_at = COALESCE(excluded.completed_at, projection_turns.completed_at),
               checkpoint_turn_count = COALESCE(excluded.checkpoint_turn_count, projection_turns.checkpoint_turn_count),
               checkpoint_ref = COALESCE(excluded.checkpoint_ref, projection_turns.checkpoint_ref),
               checkpoint_status = COALESCE(excluded.checkpoint_status, projection_turns.checkpoint_status),
               checkpoint_files_json = CASE
                 WHEN excluded.checkpoint_files_json != '[]' THEN excluded.checkpoint_files_json
                 ELSE projection_turns.checkpoint_files_json
               END",
            params![
                thread_id,
                turn_id,
                pending_message_id,
                assistant_message_id,
                state,
                requested_at,
                started_at,
                completed_at,
                checkpoint_turn_count,
                checkpoint_ref,
                checkpoint_status,
                checkpoint_files_json
            ],
        )?;
        Ok(())
    }

    pub fn get_latest_turn_json(&self, thread_id: &str) -> Result<Option<Value>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT turn_id, state, requested_at, started_at, completed_at, assistant_message_id, source_proposed_plan_thread_id, source_proposed_plan_id
                 FROM projection_turns
                 WHERE thread_id = ?1 AND turn_id IS NOT NULL
                 ORDER BY row_id DESC LIMIT 1",
                params![thread_id],
                |r| {
                    let Some(turn_id) = r.get::<_, Option<String>>(0)? else {
                        return Ok(Value::Null);
                    };
                    let state_raw = r.get::<_, String>(1)?;
                    let state = match state_raw.as_str() {
                        "running" | "interrupted" | "completed" | "error" => state_raw,
                        _ => "running".to_string(),
                    };
                    let mut obj = json!({
                        "turnId": turn_id,
                        "state": state,
                        "requestedAt": r.get::<_, String>(2)?,
                        "startedAt": r.get::<_, Option<String>>(3)?,
                        "completedAt": r.get::<_, Option<String>>(4)?,
                        "assistantMessageId": r.get::<_, Option<String>>(5)?,
                    });
                    if let (Some(pt), Some(pp)) = (
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                    ) {
                        obj["sourceProposedPlan"] = json!({ "threadId": pt, "planId": pp });
                    }
                    Ok(obj)
                },
            )
            .optional()
            .map(|opt| opt.filter(|v| !v.is_null()))
            .map_err(Into::into)
    }

    pub fn list_thread_checkpoints_json(
        &self,
        thread_id: &str,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT turn_id, checkpoint_turn_count, checkpoint_ref, checkpoint_status, checkpoint_files_json, assistant_message_id, started_at, completed_at
             FROM projection_turns
             WHERE thread_id = ?1 AND turn_id IS NOT NULL AND checkpoint_turn_count IS NOT NULL AND checkpoint_ref IS NOT NULL AND completed_at IS NOT NULL
             ORDER BY checkpoint_turn_count ASC",
        )?;
        let rows = stmt
            .query_map(params![thread_id], |r| {
                let files: Value =
                    serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_else(|_| json!([]));
                let status = r
                    .get::<_, Option<String>>(3)?
                    .filter(|s| matches!(s.as_str(), "ready" | "missing" | "error"))
                    .unwrap_or_else(|| "ready".to_string());
                let mut obj = json!({
                    "turnId": r.get::<_, String>(0)?,
                    "checkpointTurnCount": r.get::<_, i64>(1)?.max(0),
                    "checkpointRef": r.get::<_, String>(2)?,
                    "status": status,
                    "assistantMessageId": r.get::<_, Option<String>>(5)?,
                    "completedAt": r.get::<_, String>(7)?,
                });
                obj["files"] = files;
                if let Some(started_at) = r.get::<_, Option<String>>(6)? {
                    obj["startedAt"] = Value::String(started_at);
                }
                Ok(obj)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn insert_thread_activity(
        &self,
        activity_id: &str,
        thread_id: &str,
        turn_id: Option<&str>,
        tone: &str,
        kind: &str,
        summary: &str,
        payload_json: &str,
        sequence: Option<i64>,
        created_at: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "INSERT INTO projection_thread_activities (
               activity_id, thread_id, turn_id, tone, kind, summary, payload_json, created_at, sequence
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(activity_id) DO UPDATE SET
               tone = excluded.tone,
               kind = excluded.kind,
               summary = excluded.summary,
               payload_json = excluded.payload_json,
               sequence = COALESCE(excluded.sequence, projection_thread_activities.sequence)",
            params![activity_id, thread_id, turn_id, tone, kind, summary, payload_json, created_at, sequence],
        )?;
        Ok(())
    }

    pub fn list_thread_activities_json(
        &self,
        thread_id: &str,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        self.thread_activities_json(thread_id, None)
    }

    /// Where the web client's activity window starts, in list order, or `None` when it keeps
    /// everything. Same rule as `capThreadActivities` in `storeNormalization.ts`: the newest
    /// [`CLIENT_ACTIVITY_WINDOW`] rows, without the rest of a turn that the cut would split.
    fn client_activity_window_start(
        &self,
        thread_id: &str,
    ) -> Result<Option<(i64, i64)>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT COALESCE(sequence, 0), rowid, turn_id FROM projection_thread_activities
             WHERE thread_id = ?1 ORDER BY COALESCE(sequence, 0) ASC, rowid ASC",
        )?;
        let rows = stmt
            .query_map(params![thread_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let minimum = rows.len().saturating_sub(CLIENT_ACTIVITY_WINDOW);
        if minimum == 0 {
            return Ok(None);
        }
        let split_turn = &rows[minimum - 1].2;
        let aligned = minimum
            + rows[minimum..]
                .iter()
                .take_while(|row| row.2 == *split_turn)
                .count();
        // One turn larger than the window: a part of it is better than nothing.
        let start = if aligned == rows.len() {
            minimum
        } else {
            aligned
        };
        Ok(Some((rows[start].0, rows[start].1)))
    }

    /// With `tools_from`, tool calls before that place are left out; every other kind stays,
    /// because the client keeps task state and requests from outside its window.
    fn thread_activities_json(
        &self,
        thread_id: &str,
        tools_from: Option<(i64, i64)>,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let (from_sequence, from_rowid) = tools_from.unzip();
        let mut stmt = self.conn.prepare(
            "SELECT activity_id, tone, kind, summary, payload_json, turn_id, sequence, created_at,
                    -- Server-created activities store the orchestration event sequence of
                    -- their own append event; provider activities keep the runtime sequence.
                    CASE WHEN activity.sequence IS NOT NULL AND EXISTS (
                      SELECT 1 FROM orchestration_events AS appended
                      WHERE appended.sequence = activity.sequence
                        AND appended.event_type = 'thread.activity-appended'
                        -- Before the payload, which is long: runtime sequences of a thread meet
                        -- the events of others all the time.
                        AND appended.stream_id = activity.thread_id
                        AND json_extract(appended.payload_json, '$.activity.id') = activity.activity_id
                        AND json_extract(appended.payload_json, '$.activity.sequence') IS NULL
                    ) THEN 1 ELSE 0 END
             FROM projection_thread_activities AS activity
                          WHERE thread_id = ?1
               AND (?2 IS NULL OR kind NOT LIKE 'tool.%'
                    OR (COALESCE(sequence, 0), rowid) >= (?2, ?3))
             ORDER BY COALESCE(sequence, 0) ASC, rowid ASC",
        )?;
        let rows = stmt
            .query_map(params![thread_id, from_sequence, from_rowid], |r| {
                let payload: Value =
                    serde_json::from_str(r.get_ref(4)?.as_str()?).unwrap_or_else(|_| json!({}));
                let tone_raw = r.get::<_, String>(1)?;
                let tone = match tone_raw.as_str() {
                    "info" | "tool" | "approval" | "error" => tone_raw,
                    _ => "info".to_string(),
                };
                let mut obj = json!({
                    "id": r.get::<_, String>(0)?,
                    "tone": tone,
                    "kind": r.get::<_, String>(2)?,
                    "summary": r.get::<_, String>(3)?,
                    "turnId": r.get::<_, Option<String>>(5)?,
                    "createdAt": r.get::<_, String>(7)?,
                });
                // Moved in: inside `json!` it would be copied.
                obj["payload"] = payload;
                if let Some(seq) = r.get::<_, Option<i64>>(6)? {
                    obj["sequence"] = json!(seq.max(0));
                    if r.get::<_, i64>(8)? != 0 {
                        obj["sequenceSource"] = json!("orchestration");
                    }
                }
                Ok(obj)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn upsert_thread_proposed_plan(
        &self,
        plan_id: &str,
        thread_id: &str,
        turn_id: Option<&str>,
        plan_markdown: &str,
        implemented_at: Option<&str>,
        implementation_thread_id: Option<&str>,
        created_at: &str,
        updated_at: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "INSERT INTO projection_thread_proposed_plans (
               plan_id, thread_id, turn_id, plan_markdown, created_at, updated_at, implemented_at, implementation_thread_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(plan_id) DO UPDATE SET
               plan_markdown = excluded.plan_markdown,
               updated_at = excluded.updated_at,
               implemented_at = COALESCE(excluded.implemented_at, projection_thread_proposed_plans.implemented_at),
               implementation_thread_id = COALESCE(excluded.implementation_thread_id, projection_thread_proposed_plans.implementation_thread_id)",
            params![plan_id, thread_id, turn_id, plan_markdown, created_at, updated_at, implemented_at, implementation_thread_id],
        )?;
        self.refresh_actionable_plan(thread_id)
    }

    /// Whether the thread's latest plan still waits to be implemented.
    fn refresh_actionable_plan(&self, thread_id: &str) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE projection_threads SET has_actionable_proposed_plan = COALESCE((
               SELECT plan.implemented_at IS NULL FROM projection_thread_proposed_plans AS plan
               JOIN projection_threads AS thread ON thread.thread_id = plan.thread_id
               WHERE plan.thread_id = ?1
               ORDER BY CASE WHEN plan.turn_id = thread.latest_turn_id THEN 0 ELSE 1 END,
                        plan.updated_at DESC, plan.plan_id DESC
               LIMIT 1), 0)
             WHERE thread_id = ?1",
            [thread_id],
        )?;
        Ok(())
    }

    /// Records which plan a turn implements.
    pub fn set_turn_source_plan(
        &self,
        thread_id: &str,
        turn_id: &str,
        source_thread_id: &str,
        plan_id: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE projection_turns
             SET source_proposed_plan_thread_id = ?3, source_proposed_plan_id = ?4
             WHERE thread_id = ?1 AND turn_id = ?2",
            [thread_id, turn_id, source_thread_id, plan_id],
        )?;
        Ok(())
    }

    /// The thread and plan a turn implements.
    pub fn turn_source_plan(
        &self,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<Option<(String, String)>, SqliteStoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT source_proposed_plan_thread_id, source_proposed_plan_id
                 FROM projection_turns
                 WHERE thread_id = ?1 AND turn_id = ?2 AND source_proposed_plan_thread_id IS NOT NULL
                   AND source_proposed_plan_id IS NOT NULL",
                [thread_id, turn_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    pub fn list_thread_proposed_plans_json(
        &self,
        thread_id: &str,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT plan_id, turn_id, plan_markdown, implemented_at, implementation_thread_id, created_at, updated_at
             FROM projection_thread_proposed_plans WHERE thread_id = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt
            .query_map(params![thread_id], |r| {
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "turnId": r.get::<_, Option<String>>(1)?,
                    "planMarkdown": r.get::<_, String>(2)?,
                    "implementedAt": r.get::<_, Option<String>>(3)?,
                    "implementationThreadId": r.get::<_, Option<String>>(4)?,
                    "createdAt": r.get::<_, String>(5)?,
                    "updatedAt": r.get::<_, String>(6)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn upsert_provider_session_runtime(
        &self,
        thread_id: &str,
        provider_name: &str,
        provider_instance_id: Option<&str>,
        runtime_mode: &str,
        status: &str,
        resume_cursor_json: Option<&str>,
        runtime_payload_json: Option<&str>,
        last_seen_at: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "INSERT INTO provider_session_runtime (
               thread_id, provider_name, adapter_key, runtime_mode, status, last_seen_at,
               resume_cursor_json, runtime_payload_json, provider_instance_id
             ) VALUES (?1, ?2, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(thread_id) DO UPDATE SET
               provider_name = excluded.provider_name,
               adapter_key = excluded.adapter_key,
               runtime_mode = excluded.runtime_mode,
               status = excluded.status,
               last_seen_at = excluded.last_seen_at,
               resume_cursor_json = COALESCE(excluded.resume_cursor_json, provider_session_runtime.resume_cursor_json),
               runtime_payload_json = COALESCE(excluded.runtime_payload_json, provider_session_runtime.runtime_payload_json),
               provider_instance_id = COALESCE(excluded.provider_instance_id, provider_session_runtime.provider_instance_id)",
            params![
                thread_id,
                provider_name,
                runtime_mode,
                status,
                last_seen_at,
                resume_cursor_json,
                runtime_payload_json,
                provider_instance_id
            ],
        )?;
        Ok(())
    }

    /// Keeps `value` in the saved resume cursor of a thread bound to `provider`.
    pub fn set_provider_cursor_field(
        &self,
        thread_id: &str,
        provider: &str,
        key: &str,
        value: &Value,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE provider_session_runtime
             SET resume_cursor_json = json_set(resume_cursor_json, '$.' || ?3, json(?4))
             WHERE thread_id = ?1 AND provider_name = ?2 AND json_valid(resume_cursor_json)
               AND json_type(resume_cursor_json) = 'object'",
            params![thread_id, provider, key, value.to_string()],
        )?;
        Ok(())
    }

    pub fn clear_provider_session_runtime(&self, thread_id: &str) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "DELETE FROM provider_session_runtime WHERE thread_id = ?1",
            params![thread_id],
        )?;
        Ok(())
    }

    fn normalize_persisted_model_selection(raw: Option<String>) -> Value {
        let mut ms: Value = raw
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({ "provider": "codex", "model": "gpt-5.4" }));
        Self::normalize_model_selection(&mut ms);
        ms
    }

    pub fn normalize_model_selection(ms: &mut Value) {
        if let Some(obj) = ms.as_object_mut() {
            // A removed provider's model and options mean nothing to another one, so the
            // selection falls back to the defaults (TypeScript `ModelSelection` decode).
            let reference = match obj.get("provider").filter(|p| !p.is_null()) {
                Some(provider) => Some(provider),
                None => obj.get("instanceId"),
            };
            if reference
                .and_then(Value::as_str)
                .is_some_and(saint_contracts::is_removed_provider_reference)
            {
                *ms = json!({
                    "provider": "codex",
                    "instanceId": "codex",
                    "model": saint_contracts::DEFAULT_CODEX_MODEL,
                });
                return;
            }
            if let Some(p) = obj.get("provider").and_then(Value::as_str) {
                match p {
                    "gemini" => {
                        obj.insert("provider".into(), json!("antigravity"));
                    }
                    "kilo" => {
                        obj.insert("provider".into(), json!("opencode"));
                    }
                    _ => {}
                }
            }
            if obj
                .get("instanceId")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            {
                if let Some(p) = obj
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                {
                    obj.insert("instanceId".into(), Value::String(p));
                }
            }
        }
    }

    fn build_thread_json_row(
        &self,
        thread_id: &str,
        include_details: bool,
        for_client: bool,
    ) -> Result<Option<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT thread_id, project_id, title, branch, worktree_path, latest_turn_id, created_at, updated_at,
                    runtime_mode, interaction_mode, model_selection_json, env_mode, archived_at, is_pinned,
                    parent_thread_id, goal, working_directory, associated_worktree_path, associated_worktree_branch,
                    associated_worktree_ref, create_branch_flow_completed, creation_source, source_thread_id,
                    source_turn_id, fork_source_thread_id, fork_source_message_id, sidechat_source_thread_id,
                    sidechat_context_json, sidechat_last_activity_at, sidechat_expired_at, last_known_pr_json,
                    latest_user_message_at, latest_human_message_at, pending_approval_count, pending_user_input_count,
                    has_actionable_proposed_plan, settled_at, snoozed_until, snooze_reminder_at, handoff_json,
                    pinned_messages_json, notes, goal_started_at, goal_paused_at, goal_achievements_json,
                    gateway_operation_id, gateway_operation_index, subagent_agent_id, subagent_nickname,
                    subagent_role, claude_cache_review_json
             FROM projection_threads WHERE thread_id = ?1 AND deleted_at IS NULL LIMIT 1",
        )?;
        let base_opt = stmt
            .query_row(params![thread_id], |r| {
                let id = r.get::<_, String>(0)?;
                let model_selection =
                    Self::normalize_persisted_model_selection(r.get::<_, Option<String>>(10)?);
                let handoff: Value = r
                    .get::<_, Option<String>>(39)?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or(Value::Null);
                let last_known_pr: Value = r
                    .get::<_, Option<String>>(30)?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or(Value::Null);
                let sidechat_ctx: Value = r
                    .get::<_, Option<String>>(27)?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or(Value::Null);
                let mut obj = json!({
                    "id": id,
                    "projectId": r.get::<_, String>(1)?,
                    "title": r.get::<_, String>(2)?,
                    "branch": r.get::<_, Option<String>>(3)?,
                    "worktreePath": r.get::<_, Option<String>>(4)?,
                    "workingDirectory": r.get::<_, Option<String>>(16)?,
                    "associatedWorktreePath": r.get::<_, Option<String>>(17)?,
                    "associatedWorktreeBranch": r.get::<_, Option<String>>(18)?,
                    "associatedWorktreeRef": r.get::<_, Option<String>>(19)?,
                    "createBranchFlowCompleted": r.get::<_, i64>(20)? != 0,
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
                    "creationSource": r.get::<_, Option<String>>(21)?,
                    "sourceThreadId": r.get::<_, Option<String>>(22)?,
                    "sourceTurnId": r.get::<_, Option<String>>(23)?,
                    "forkSourceThreadId": r.get::<_, Option<String>>(24)?,
                    "sidechatSourceThreadId": r.get::<_, Option<String>>(26)?,
                    "sidechatContext": sidechat_ctx,
                    "sidechatLastActivityAt": r.get::<_, Option<String>>(28)?,
                    "sidechatExpiredAt": r.get::<_, Option<String>>(29)?,
                    "lastKnownPr": last_known_pr,
                    "hasPendingApprovals": r.get::<_, i64>(33)? > 0,
                    "hasPendingUserInput": r.get::<_, i64>(34)? > 0,
                    "hasActionableProposedPlan": r.get::<_, i64>(35)? != 0,
                    "settledAt": r.get::<_, Option<String>>(36)?,
                    "snoozedUntil": r.get::<_, Option<String>>(37)?,
                    "snoozeReminderAt": r.get::<_, Option<String>>(38)?,
                    "handoff": handoff,
                    "session": Value::Null,
                });
                if include_details {
                    obj["deletedAt"] = Value::Null;
                }
                obj["gatewayOperationId"] = json!(r.get::<_, Option<String>>(45)?);
                obj["gatewayOperationIndex"] = json!(r.get::<_, Option<i64>>(46)?);
                obj["subagentAgentId"] = json!(r.get::<_, Option<String>>(47)?);
                obj["subagentNickname"] = json!(r.get::<_, Option<String>>(48)?);
                obj["subagentRole"] = json!(r.get::<_, Option<String>>(49)?);
                if let Some(review) = r
                    .get::<_, Option<String>>(50)?
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .filter(|v| !v.is_null())
                {
                    obj["claudeCacheReview"] = review;
                }
                if let Some(fm) = r.get::<_, Option<String>>(25)? {
                    obj["forkSourceMessageId"] = Value::String(fm);
                }
                obj["latestUserMessageAt"] = json!(r.get::<_, Option<String>>(31)?);
                obj["latestHumanMessageAt"] = json!(r.get::<_, Option<String>>(32)?);
                let goal = r.get::<_, Option<String>>(15)?;
                if !include_details || goal.is_some() {
                    obj["goal"] = Value::String(goal.unwrap_or_default());
                }
                for (key, column) in [("goalStartedAt", 42), ("goalPausedAt", 43)] {
                    let value = r.get::<_, Option<String>>(column)?;
                    if !include_details || value.is_some() {
                        obj[key] = json!(value);
                    }
                }
                if include_details {
                    if let Some(notes) = r.get::<_, Option<String>>(41)? {
                        obj["notes"] = Value::String(notes);
                    }
                    if let Some(pm) = r
                        .get::<_, Option<String>>(40)?
                        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    {
                        obj["pinnedMessages"] = pm;
                    }
                    if let Some(ga) = r
                        .get::<_, Option<String>>(44)?
                        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    {
                        obj["goalAchievements"] = ga;
                    }
                }
                Ok(obj)
            })
            .optional()?;

        let Some(mut obj) = base_opt else {
            return Ok(None);
        };
        if let Ok(Some(session)) = self.get_thread_session_json(thread_id) {
            obj["session"] = session;
        }
        if let Ok(Some(latest_turn)) = self.get_latest_turn_json(thread_id) {
            obj["latestTurn"] = latest_turn;
        }
        // Provenance flag for threads created by a completed project import.
        let is_project_import = self
            .conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM project_import_origins
                 WHERE thread_id = ?1 AND status = 'completed')",
                params![thread_id],
                |r| r.get::<_, bool>(0),
            )
            .unwrap_or(false);
        if is_project_import {
            obj["isProjectImport"] = Value::Bool(true);
        }
        if include_details {
            let mut statement = self.conn.prepare(
                "SELECT interaction_kind, request_id, turn_id, lifecycle_generation, status,
                        decision, response_command_id, response_requested_at, created_at, resolved_at
                 FROM projection_pending_interactions WHERE thread_id = ?1 AND status <> 'confirmed'
                 ORDER BY created_at, interaction_kind, request_id"
            )?;
            let interactions = statement
                .query_map([thread_id], |row| {
                    Ok(json!({
                        "interactionKind": row.get::<_,String>(0)?,
                        "requestId": row.get::<_,String>(1)?,
                        "threadId": thread_id,
                        "turnId": row.get::<_,Option<String>>(2)?,
                        "lifecycleGeneration": row.get::<_,Option<String>>(3)?,
                        "status": row.get::<_,String>(4)?,
                        "decision": row.get::<_,Option<String>>(5)?,
                        "responseCommandId": row.get::<_,Option<String>>(6)?,
                        "responseRequestedAt": row.get::<_,Option<String>>(7)?,
                        "createdAt": row.get::<_,String>(8)?,
                        "resolvedAt": row.get::<_,Option<String>>(9)?,
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let activities = if for_client {
                let start = self.client_activity_window_start(thread_id)?;
                let mut activities = self.thread_activities_json(thread_id, start)?;
                for activity in &mut activities {
                    drop_repeated_tool_output(&mut activity["payload"]);
                }
                activities
            } else {
                self.list_thread_activities_json(thread_id)?
            };
            // An absent field enables activity replay in clients with pre-settlement history.
            if !interactions.is_empty() || !activities.iter().any(|activity| {
                matches!(activity["kind"].as_str(), Some("approval.requested" | "user-input.requested"))
            }) || self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM projection_pending_interactions WHERE thread_id=?1)",
                [thread_id], |row| row.get::<_,bool>(0),
            )? {
                obj["pendingInteractions"] = Value::Array(interactions);
            }
            obj["messages"] = Value::Array(self.list_thread_messages_json(thread_id)?);
            obj["activities"] = Value::Array(activities);
            obj["proposedPlans"] = Value::Array(self.list_thread_proposed_plans_json(thread_id)?);
            obj["checkpoints"] = Value::Array(self.list_thread_checkpoints_json(thread_id)?);
        }
        Ok(Some(obj))
    }

    pub fn has_live_project_event(&self) -> Result<bool, SqliteStoreError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (
                SELECT 1 FROM orchestration_events AS created
                WHERE created.aggregate_kind='project' AND created.event_type='project.created'
                  AND NOT EXISTS (
                    SELECT 1 FROM orchestration_events AS deleted
                    WHERE deleted.aggregate_kind='project' AND deleted.stream_id=created.stream_id
                      AND deleted.event_type='project.deleted' AND deleted.sequence > created.sequence
                  )
            )",
            [],
            |row| row.get(0),
        )?)
    }

    pub fn list_threads_shell_json(&self) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT thread_id FROM projection_threads WHERE deleted_at IS NULL ORDER BY created_at ASC, thread_id ASC",
        )?;
        let ids: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(row) = self.build_thread_json_row(&id, false, false)? {
                out.push(row);
            }
        }
        Ok(out)
    }

    /// The threads whose last turn completed between two times, with when it did.
    pub fn threads_resting_between(
        &self,
        from: &str,
        to: &str,
    ) -> Result<Vec<(String, String)>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT thread.thread_id, turn.completed_at
             FROM projection_turns turn
             JOIN projection_threads thread
               ON thread.thread_id = turn.thread_id AND thread.latest_turn_id = turn.turn_id
             WHERE turn.turn_id IS NOT NULL AND turn.completed_at BETWEEN ?1 AND ?2
               AND turn.state = 'completed'
               AND thread.deleted_at IS NULL AND thread.archived_at IS NULL
             ORDER BY turn.completed_at",
        )?;
        let rows = stmt.query_map([from, to], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn list_threads_json(&self) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT thread_id FROM projection_threads WHERE deleted_at IS NULL ORDER BY created_at ASC, thread_id ASC",
        )?;
        let ids: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(row) = self.build_thread_json_row(&id, true, false)? {
                out.push(row);
            }
        }
        Ok(out)
    }

    pub fn get_thread_shell_json(
        &self,
        thread_id: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
        self.build_thread_json_row(thread_id, false, false)
    }

    /// Message-content search over live threads: one row per thread (its best user hit,
    /// else assistant), newest thread first. Every token must appear in the message.
    /// Returns `(thread_id, body, match_count)`.
    pub fn search_thread_messages(
        &self,
        tokens: &[String],
        limit: usize,
    ) -> Result<Vec<(String, String, i64)>, SqliteStoreError> {
        self.search_thread_messages_for_owner(tokens, limit, None)
    }

    /// [`Self::search_thread_messages`] limited to projects owned by `owner` when it is
    /// set (a client-scoped server). Filtering in the query, not after `LIMIT`, keeps a
    /// scoped client from getting few or no hits when other clients' threads match first.
    pub fn search_thread_messages_for_owner(
        &self,
        tokens: &[String],
        limit: usize,
        owner: Option<&str>,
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
        let owner_filter = if owner.is_some() {
            format!(
                "\n                 AND projects.owner_client_id = ?{}",
                tokens.len() + 2
            )
        } else {
            String::new()
        };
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
                 AND {predicates}{owner_filter}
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
        let mut values: Vec<rusqlite::types::Value> = tokens
            .iter()
            .map(|t| rusqlite::types::Value::Text(t.clone()))
            .collect();
        values.push(rusqlite::types::Value::Integer(
            i64::try_from(limit).unwrap_or(i64::MAX),
        ));
        if let Some(owner) = owner {
            values.push(rusqlite::types::Value::Text(owner.to_string()));
        }
        let mut statement = self.conn.prepare(&sql)?;
        let rows = statement
            .query_map(rusqlite::params_from_iter(values), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, i64>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Every pull request a thread watches for "Auto-fix CI", as contract JSON.
    pub fn list_pull_request_auto_fix_json(
        &self,
        thread_id: &str,
    ) -> Result<Vec<Value>, SqliteStoreError> {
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
    pub fn delete_pull_request_auto_fix(
        &self,
        thread_id: &str,
        pull_request_url: &str,
    ) -> Result<usize, SqliteStoreError> {
        Ok(self.conn.execute(
            "DELETE FROM pull_request_auto_fix
             WHERE thread_id = ?1 AND (pull_request_url = ?2 OR requested_pull_request_url = ?2)",
            params![thread_id, pull_request_url],
        )?)
    }

    pub fn list_pull_request_pins(
        &self,
    ) -> Result<std::collections::HashSet<(String, String, i64)>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT project_id, repository_key, pull_request_number FROM project_pull_request_pins",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?
            .collect::<Result<std::collections::HashSet<_>, _>>()?;
        Ok(rows)
    }

    /// Pins or unpins a pull request or issue. False when the project has no pin left.
    pub fn set_pull_request_pin(
        &self,
        project_id: &str,
        repository_key: &str,
        pull_request_number: i64,
        is_pinned: bool,
    ) -> Result<bool, SqliteStoreError> {
        let repo_key = repository_key.trim().to_ascii_lowercase();
        if is_pinned {
            let known = "SELECT 1 FROM project_pull_request_pins
                 WHERE project_id = ?1 AND LOWER(repository_key) = ?2 AND pull_request_number = ?3";
            let pin = params![project_id, repo_key, pull_request_number];
            if self.conn.prepare(known)?.exists(pin)? {
                return Ok(true);
            }
            let added = self.conn.execute(
                "INSERT INTO project_pull_request_pins (project_id, repository_key, pull_request_number)
                 SELECT ?1, ?2, ?3 WHERE
                   (SELECT COUNT(*) FROM project_pull_request_pins WHERE project_id = ?1) < ?4",
                params![project_id, repo_key, pull_request_number, crate::MAX_PROJECT_PINS],
            )?;
            return Ok(added > 0);
        } else {
            self.conn.execute(
                "DELETE FROM project_pull_request_pins
                 WHERE project_id = ?1 AND LOWER(repository_key) = ?2 AND pull_request_number = ?3",
                params![project_id, repo_key, pull_request_number],
            )?;
        }
        Ok(true)
    }

    /// Writes down that an agent sleeps until its next message.
    pub fn record_hibernation(
        &self,
        thread_id: &str,
        provider: &str,
        reason: &str,
        at: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "INSERT INTO economy_hibernation (thread_id, provider, reason, hibernated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (thread_id) DO UPDATE SET provider = excluded.provider,
               reason = excluded.reason, hibernated_at = excluded.hibernated_at",
            params![thread_id, provider, reason, at],
        )?;
        Ok(())
    }

    pub fn remove_hibernation(&self, thread_id: &str) -> Result<bool, SqliteStoreError> {
        let removed = self.conn.execute(
            "DELETE FROM economy_hibernation WHERE thread_id = ?1",
            params![thread_id],
        )?;
        Ok(removed > 0)
    }

    /// The thread, provider and time of each sleeping agent, the latest first.
    pub fn hibernated_agents(&self) -> Result<Vec<(String, String, String)>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT thread_id, provider, hibernated_at FROM economy_hibernation
             ORDER BY hibernated_at DESC",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn threads_with_pending_flow_messages(
        &self,
    ) -> Result<std::collections::HashSet<String>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT n.thread_id FROM sap_messages m
             JOIN flow_nodes n ON n.flow_id = m.flow_id AND n.node_id = m.to_node
             WHERE m.state = 'pending' AND n.thread_id IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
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

    /// The thread as the web client shows it: without the tool calls that it would drop and
    /// without tool output that is there twice.
    pub fn get_thread_client_json(
        &self,
        thread_id: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
        self.build_thread_json_row(thread_id, true, true)
    }

    pub fn get_thread_json(&self, thread_id: &str) -> Result<Option<Value>, SqliteStoreError> {
        self.build_thread_json_row(thread_id, true, false)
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
        self.upsert_thread_message_full(
            thread_id,
            message_id,
            turn_id,
            role,
            text,
            is_streaming,
            None,
            None,
            None,
            "native",
            None,
            None,
            created_at,
            created_at,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_thread_message_full(
        &self,
        thread_id: &str,
        message_id: &str,
        turn_id: Option<&str>,
        role: &str,
        text: &str,
        is_streaming: bool,
        attachments_json: Option<&str>,
        skills_json: Option<&str>,
        mentions_json: Option<&str>,
        source: &str,
        dispatch_mode: Option<&str>,
        dispatch_origin: Option<&str>,
        created_at: &str,
        updated_at: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "INSERT INTO projection_thread_messages (
               message_id, thread_id, turn_id, role, text, is_streaming, created_at, updated_at,
               attachments_json, source, skills_json, mentions_json, dispatch_mode, dispatch_origin
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(thread_id, message_id) DO UPDATE SET
               turn_id = COALESCE(excluded.turn_id, projection_thread_messages.turn_id),
               text = excluded.text,
               is_streaming = excluded.is_streaming,
               updated_at = excluded.updated_at,
               attachments_json = COALESCE(excluded.attachments_json, projection_thread_messages.attachments_json),
               skills_json = COALESCE(excluded.skills_json, projection_thread_messages.skills_json),
               mentions_json = COALESCE(excluded.mentions_json, projection_thread_messages.mentions_json)",
            params![
                message_id,
                thread_id,
                turn_id,
                role,
                text,
                if is_streaming { 1 } else { 0 },
                created_at,
                updated_at,
                attachments_json,
                source,
                skills_json,
                mentions_json,
                dispatch_mode,
                dispatch_origin
            ],
        )?;
        Ok(())
    }

    pub fn list_thread_messages_json(
        &self,
        thread_id: &str,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        self.thread_messages_json(thread_id, None)
    }

    pub fn thread_message_json(
        &self,
        thread_id: &str,
        message_id: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
        Ok(self.thread_messages_json(thread_id, Some(message_id))?.pop())
    }

    /// The user's messages that the turns before `turn_id` ended without an answer to, oldest
    /// first: nothing was said or done after them since the last turn that completed.
    pub fn unanswered_user_messages_json(
        &self,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "WITH ended AS (
               SELECT turn_id, pending_message_id FROM projection_turns
               WHERE thread_id = ?1 AND turn_id IS NOT NULL AND turn_id != ?2
                 AND state IN ('interrupted', 'error')
                 AND row_id > COALESCE((SELECT MAX(row_id) FROM projection_turns
                   WHERE thread_id = ?1 AND turn_id != ?2 AND state = 'completed'), 0)
             ), output AS (
               SELECT MAX(at) AS last FROM (
                 SELECT MAX(created_at) AS at FROM projection_thread_messages
                 WHERE thread_id = ?1 AND role = 'assistant'
                 UNION ALL
                 SELECT MAX(created_at) FROM projection_thread_activities
                 WHERE thread_id = ?1 AND turn_id IN (SELECT turn_id FROM ended)
                   AND (kind LIKE 'tool.%' OR (kind = 'task.progress' AND tone = 'tool'))
               )
             ), stopped AS (
               -- The user stopped the thread before the agent read these, and no turn since then
               -- did anything. What the stopped turn itself said does not answer them.
               SELECT q.message_id FROM queued_turn_promotions q
               JOIN projection_thread_messages waited
                 ON waited.thread_id = q.thread_id AND waited.message_id = q.message_id
               WHERE q.thread_id = ?1 AND q.state = 'cancelled' AND q.claim_owner = 'stopped'
                 AND COALESCE(waited.dispatch_origin, 'user') = 'user'
                 AND NOT EXISTS (SELECT 1 FROM projection_turns t
                   WHERE t.thread_id = ?1 AND t.turn_id != ?2 AND t.requested_at > q.updated_at
                     AND (t.state = 'completed'
                       OR EXISTS (SELECT 1 FROM projection_thread_messages said
                         WHERE said.thread_id = ?1 AND said.turn_id = t.turn_id
                           AND said.role = 'assistant')
                       OR EXISTS (SELECT 1 FROM projection_thread_activities did
                         WHERE did.thread_id = ?1 AND did.turn_id = t.turn_id
                           AND did.kind LIKE 'tool.%')))
             )
             SELECT m.message_id FROM projection_thread_messages m
             WHERE m.thread_id = ?1 AND m.role = 'user'
               AND (m.turn_id IN (SELECT turn_id FROM ended)
                 OR m.message_id IN (SELECT pending_message_id FROM ended)
                 -- Stopped before it got a turn. One from the queue waits there, or was taken out.
                 OR (m.turn_id IS NULL AND m.source = 'native'
                   AND m.rowid < (SELECT own.rowid FROM projection_thread_messages own
                     JOIN projection_turns t ON t.thread_id = own.thread_id
                       AND t.pending_message_id = own.message_id
                     WHERE t.thread_id = ?1 AND t.turn_id = ?2)
                   AND NOT EXISTS (SELECT 1 FROM projection_turns t
                     WHERE t.thread_id = ?1 AND t.pending_message_id = m.message_id)
                   AND NOT EXISTS (SELECT 1 FROM queued_turn_promotions q
                     WHERE q.thread_id = ?1 AND q.message_id = m.message_id
                       AND q.state != 'promoted'))
                 OR m.message_id IN (SELECT message_id FROM stopped))
               AND m.message_id NOT IN (SELECT pending_message_id FROM projection_turns
                 WHERE thread_id = ?1 AND turn_id = ?2 AND pending_message_id IS NOT NULL)
               AND (m.created_at > COALESCE((SELECT last FROM output), '')
                 OR m.message_id IN (SELECT message_id FROM stopped))
             ORDER BY m.rowid ASC",
        )?;
        let ids = stmt
            .query_map(params![thread_id, turn_id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut messages = Vec::new();
        for id in ids {
            messages.extend(self.thread_messages_json(thread_id, Some(&id))?);
        }
        Ok(messages)
    }

    /// A user message is saved before its turn exists, so its turn is the one started for it.
    fn thread_messages_json(
        &self,
        thread_id: &str,
        message_id: Option<&str>,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT message_id, thread_id,
                    COALESCE(turn_id, CASE WHEN role = 'user' THEN (
                      SELECT started.turn_id FROM projection_turns started
                      WHERE started.thread_id = projection_thread_messages.thread_id
                        AND started.pending_message_id = projection_thread_messages.message_id
                      ORDER BY started.row_id DESC LIMIT 1
                    ) END),
                    role,
                    COALESCE(json_extract(text_json, '$'), text) AS body,
                    is_streaming, created_at, updated_at,
                    attachments_json, source, skills_json, mentions_json,
                    dispatch_mode, dispatch_origin, starts_new_turn, async_user_input_json,
                    queue.state, queue.promoted_at
             FROM projection_thread_messages
             LEFT JOIN (
               SELECT message_id AS queued_id, state, promoted_at,
                 MAX(queued_event_sequence)
               FROM queued_turn_promotions WHERE thread_id = ?1 GROUP BY message_id
             ) queue ON queue.queued_id = message_id
             WHERE thread_id = ?1 AND (?2 IS NULL OR message_id = ?2) ORDER BY rowid ASC",
        )?;
        let rows = stmt
            .query_map(params![thread_id, message_id], |r| {
                let source = r
                    .get::<_, Option<String>>(9)?
                    .filter(|s| {
                        matches!(
                            s.as_str(),
                            "native" | "async-user-input" | "handoff-import" | "fork-import"
                        )
                    })
                    .unwrap_or_else(|| "native".to_string());
                let id = r.get::<_, String>(0)?;
                let mut obj = json!({
                    "id": id,
                    "role": r.get::<_, String>(3)?,
                    "text": r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                    "turnId": r.get::<_, Option<String>>(2)?,
                    "streaming": r.get::<_, i64>(5)? != 0,
                    "source": source,
                    "createdAt": r.get::<_, String>(6)?,
                    "updatedAt": r.get::<_, String>(7)?,
                });
                if let Some(mut att) = r
                    .get::<_, Option<String>>(8)?
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
                {
                    with_selection_ids(&mut att, &id);
                    obj["attachments"] = att;
                }
                if let Some(sk) = r
                    .get::<_, Option<String>>(10)?
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
                {
                    obj["skills"] = sk;
                }
                if let Some(mn) = r
                    .get::<_, Option<String>>(11)?
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
                {
                    obj["mentions"] = mn;
                }
                if let Some(dm) = r
                    .get::<_, Option<String>>(12)?
                    .filter(|s| matches!(s.as_str(), "queue" | "steer"))
                {
                    obj["dispatchMode"] = Value::String(dm);
                }
                if let Some(orig) = r
                    .get::<_, Option<String>>(13)?
                    .filter(|s| matches!(s.as_str(), "user" | "automation" | "agent"))
                {
                    obj["dispatchOrigin"] = Value::String(orig);
                }
                if let Some(snt) = r.get::<_, Option<i64>>(14)? {
                    obj["startsNewTurn"] = Value::Bool(snt != 0);
                }
                if let Some(aui) = r
                    .get::<_, Option<String>>(15)?
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                {
                    obj["asyncUserInput"] = aui;
                }
                match r.get::<_, Option<String>>(16)?.as_deref() {
                    // The agent has not read it yet.
                    Some("queued" | "promoting") => obj["waiting"] = Value::Bool(true),
                    // It read it in the middle of a turn, some time after it was sent.
                    Some("promoted") if obj["startsNewTurn"] == false => {
                        if let Some(read_at) = r.get::<_, Option<String>>(17)? {
                            obj["readAt"] = Value::String(read_at);
                        }
                    }
                    _ => {}
                }
                Ok(obj)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_spaces_json(&self) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT space_id, name, icon, sort_order, created_at, updated_at, owner_client_id
             FROM projection_spaces WHERE deleted_at IS NULL ORDER BY sort_order ASC, created_at ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "name": r.get::<_, String>(1)?,
                    "icon": r.get::<_, String>(2)?,
                    "sortOrder": r.get::<_, i64>(3)?.max(0),
                    "ownerClientId": r.get::<_, Option<String>>(6)?,
                    "createdAt": r.get::<_, String>(4)?,
                    "updatedAt": r.get::<_, String>(5)?,
                    "deletedAt": Value::Null,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_space_json(&self, space_id: &str) -> Result<Option<Value>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT space_id, name, icon, sort_order, created_at, updated_at, owner_client_id
                 FROM projection_spaces WHERE space_id = ?1 AND deleted_at IS NULL LIMIT 1",
                params![space_id],
                |r| {
                    Ok(json!({
                        "id": r.get::<_, String>(0)?,
                        "name": r.get::<_, String>(1)?,
                        "icon": r.get::<_, String>(2)?,
                        "sortOrder": r.get::<_, i64>(3)?.max(0),
                        "ownerClientId": r.get::<_, Option<String>>(6)?,
                        "createdAt": r.get::<_, String>(4)?,
                        "updatedAt": r.get::<_, String>(5)?,
                        "deletedAt": Value::Null,
                    }))
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn upsert_space(
        &self,
        space_id: &str,
        name: &str,
        icon: &str,
        owner_client_id: Option<&str>,
        created_at: &str,
        updated_at: &str,
    ) -> Result<Value, SqliteStoreError> {
        let next_order: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(sort_order) + 1, 0) FROM projection_spaces WHERE deleted_at IS NULL",
            [],
            |r| r.get(0),
        )?;
        self.conn.execute(
            "INSERT INTO projection_spaces (space_id, name, icon, sort_order, created_at, updated_at, deleted_at, owner_client_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7)
             ON CONFLICT(space_id) DO UPDATE SET
               name = excluded.name,
               icon = excluded.icon,
               updated_at = excluded.updated_at,
               deleted_at = NULL",
            params![space_id, name, icon, next_order, created_at, updated_at, owner_client_id],
        )?;
        Ok(self.get_space_json(space_id)?.unwrap_or_else(|| {
            json!({
                "id": space_id,
                "name": name,
                "icon": icon,
                "sortOrder": next_order.max(0),
                "ownerClientId": owner_client_id,
                "createdAt": created_at,
                "updatedAt": updated_at,
                "deletedAt": Value::Null,
            })
        }))
    }

    pub fn update_space_meta(
        &self,
        space_id: &str,
        name: Option<&str>,
        icon: Option<&str>,
        updated_at: &str,
    ) -> Result<bool, SqliteStoreError> {
        let changed = self.conn.execute(
            "UPDATE projection_spaces SET
               name = COALESCE(?1, name),
               icon = COALESCE(?2, icon),
               updated_at = ?3
             WHERE space_id = ?4 AND deleted_at IS NULL",
            params![name, icon, updated_at, space_id],
        )?;
        Ok(changed > 0)
    }

    pub fn soft_delete_space(
        &self,
        space_id: &str,
        updated_at: &str,
    ) -> Result<bool, SqliteStoreError> {
        let changed = self.conn.execute(
            "UPDATE projection_spaces SET deleted_at = ?1, updated_at = ?1 WHERE space_id = ?2 AND deleted_at IS NULL",
            params![updated_at, space_id],
        )?;
        let _ = self.conn.execute(
            "UPDATE projection_projects SET space_id = NULL, updated_at = ?1 WHERE space_id = ?2 AND deleted_at IS NULL",
            params![updated_at, space_id],
        );
        Ok(changed > 0)
    }

    pub fn reorder_spaces(
        &self,
        ordered_ids: &[String],
        updated_at: &str,
    ) -> Result<(), SqliteStoreError> {
        for (idx, sid) in ordered_ids.iter().enumerate() {
            self.conn.execute(
                "UPDATE projection_spaces SET sort_order = ?1, updated_at = ?2 WHERE space_id = ?3 AND deleted_at IS NULL",
                params![idx as i64, updated_at, sid],
            )?;
        }
        Ok(())
    }

    pub fn assign_projects_to_space(
        &self,
        space_id: &str,
        project_ids: &[String],
        updated_at: &str,
    ) -> Result<(), SqliteStoreError> {
        for pid in project_ids {
            self.conn.execute(
                "UPDATE projection_projects SET space_id = ?1, updated_at = ?2 WHERE project_id = ?3 AND deleted_at IS NULL",
                params![space_id, updated_at, pid],
            )?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Todos (TypeScript `TodoRepository.ts`)
    // -----------------------------------------------------------------------

    /// Every to-do, oldest first.
    pub fn list_todos_json(&self) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TODO_COLUMNS} FROM todos ORDER BY created_at ASC, todo_id ASC"
        ))?;
        let rows = stmt
            .query_map([], todo_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_todo_json(&self, todo_id: &str) -> Result<Option<Value>, SqliteStoreError> {
        self.conn
            .query_row(
                &format!("SELECT {TODO_COLUMNS} FROM todos WHERE todo_id = ?1"),
                params![todo_id],
                todo_row,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Stores a new to-do; `None` when its id is already stored.
    pub fn insert_todo(&self, todo: &Value) -> Result<Option<Value>, SqliteStoreError> {
        let text = |key: &str| todo[key].as_str().map(ToString::to_string);
        self.conn
            .query_row(
                &format!(
                    "INSERT INTO todos (todo_id, title, notes, priority, project_id, due_date,
                       thread_id, delegation_base_turn_id, linked_at, completed_at, created_at,
                       updated_at, owner_client_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                     ON CONFLICT (todo_id) DO NOTHING
                     RETURNING {TODO_COLUMNS}"
                ),
                params![
                    text("id"),
                    text("title"),
                    text("notes"),
                    text("priority"),
                    text("projectId"),
                    text("dueDate"),
                    text("threadId"),
                    text("delegationBaseTurnId"),
                    text("linkedAt"),
                    text("completedAt"),
                    text("createdAt"),
                    text("updatedAt"),
                    text("ownerClientId"),
                ],
                todo_row,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Saves a to-do only while it still has `expected_updated_at`; `None` when it changed.
    pub fn save_todo(
        &self,
        todo: &Value,
        expected_updated_at: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
        let text = |key: &str| todo[key].as_str().map(ToString::to_string);
        self.conn
            .query_row(
                &format!(
                    "UPDATE todos SET title = ?2, notes = ?3, priority = ?4, project_id = ?5,
                       due_date = ?6, thread_id = ?7, delegation_base_turn_id = ?8,
                       linked_at = ?9, completed_at = ?10, updated_at = ?11
                     WHERE todo_id = ?1 AND updated_at = ?12
                     RETURNING {TODO_COLUMNS}"
                ),
                params![
                    text("id"),
                    text("title"),
                    text("notes"),
                    text("priority"),
                    text("projectId"),
                    text("dueDate"),
                    text("threadId"),
                    text("delegationBaseTurnId"),
                    text("linkedAt"),
                    text("completedAt"),
                    text("updatedAt"),
                    expected_updated_at,
                ],
                todo_row,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn delete_todo(&self, todo_id: &str) -> Result<bool, SqliteStoreError> {
        let changed = self
            .conn
            .execute("DELETE FROM todos WHERE todo_id = ?1", params![todo_id])?;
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
        self.conn.execute(
            "DELETE FROM automation_runs WHERE automation_id = ?1",
            params![automation_id],
        )?;
        self.conn.execute(
            "DELETE FROM automation_memory WHERE automation_id = ?1",
            params![automation_id],
        )?;
        let changed = self.conn.execute(
            "DELETE FROM automation_definitions WHERE automation_id = ?1",
            params![automation_id],
        )?;
        Ok(changed > 0)
    }

    pub fn get_automation_memory(
        &self,
        automation_id: &str,
    ) -> Result<Option<String>, SqliteStoreError> {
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

    pub fn list_ledger_events(
        &self,
        flow_id: &str,
        after_seq: i64,
    ) -> Result<Vec<Value>, SqliteStoreError> {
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

    /// Spend of every thread a flow has run on: its nodes' current threads and every thread a
    /// `node.started` ledger entry names. Per thread: the largest context-window token count,
    /// the `tool.started` activities, and the threads started from it (sub-agents).
    pub fn flow_thread_usage(
        &self,
        flow_id: &str,
    ) -> Result<Vec<FlowThreadUsage>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "WITH flow_threads(thread_id) AS (
               SELECT json_extract(payload_json, '$.threadId') FROM ledger_events
                WHERE flow_id = ?1 AND kind = 'node.started'
                  AND json_extract(payload_json, '$.threadId') IS NOT NULL
               UNION
               SELECT thread_id FROM flow_nodes WHERE flow_id = ?1 AND thread_id IS NOT NULL
             ), turn_usage AS (
               SELECT a.thread_id, a.turn_id,
                      MAX(COALESCE(
                        json_extract(a.payload_json, '$.totalProcessedTokens'),
                        json_extract(a.payload_json, '$.tokenUsage.total.totalTokens'),
                        json_extract(a.payload_json, '$.token_usage.total_token_usage.total_tokens'),
                        json_extract(a.payload_json, '$.usedTokens'),
                        json_extract(a.payload_json, '$.tokenUsage.last.totalTokens'),
                        json_extract(a.payload_json, '$.used')
                      )) AS snapshot,
                      MAX(CASE WHEN json_type(a.payload_json, '$.usage.input_tokens') = 'integer'
                          THEN json_extract(a.payload_json, '$.usage.input_tokens')
                             + COALESCE(json_extract(a.payload_json, '$.usage.output_tokens'), 0)
                             + COALESCE(json_extract(a.payload_json, '$.usage.cache_creation_input_tokens'), 0)
                             + COALESCE(json_extract(a.payload_json, '$.usage.cache_read_input_tokens'), 0)
                      END) AS claude_result
                 FROM flow_threads f JOIN projection_thread_activities a ON a.thread_id=f.thread_id
                WHERE a.kind='context-window.updated'
                GROUP BY a.thread_id, a.turn_id
             )
             SELECT f.thread_id,
               -- Claude reports per-turn spend. Codex totals and normalized snapshots
               -- are already cumulative, so repeated updates must not be added.
               (SELECT CASE WHEN SUM(claude_result) IS NULL THEN MAX(snapshot)
                            ELSE MAX(SUM(claude_result), COALESCE(MAX(snapshot), 0)) END
                  FROM turn_usage WHERE thread_id=f.thread_id),
               (SELECT COUNT(*) FROM projection_thread_activities a
                 WHERE a.thread_id = f.thread_id AND a.kind = 'tool.started'),
               (SELECT COUNT(*) FROM projection_threads t
                 WHERE COALESCE(t.source_thread_id, t.parent_thread_id) = f.thread_id)
             FROM flow_threads f
             WHERE f.thread_id LIKE 'flow-%'
             ORDER BY f.thread_id",
        )?;
        let rows = stmt
            .query_map(params![flow_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<f64>>(1)?.map(|v| v as i64),
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // -----------------------------------------------------------------------
    // Flows / Economy / SAP / Cyber Security / Project Agents / External MCP
    // -----------------------------------------------------------------------

    pub fn ended_flow_running_nodes(
        &self,
    ) -> Result<Vec<(String, String, String)>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT n.flow_id, n.node_id, n.thread_id FROM flow_nodes n
             JOIN flow_runs r ON r.flow_id = n.flow_id
             WHERE r.status IN ('completed', 'failed', 'cancelled')
               AND n.status = 'running' AND n.thread_id IS NOT NULL",
        )?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_flow_runs_json(&self) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT record_json FROM flow_runs ORDER BY created_at DESC",
        )?;
        let rows = stmt
            .query_map([], flow_record)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn upsert_flow_run(
        &self,
        flow_id: &str,
        project_id: &str,
        status: &str,
        revision: i64,
        record_json: &str,
    ) -> Result<(), SqliteStoreError> {
        let now = now_iso();
        self.conn.execute(
            "INSERT INTO flow_runs (flow_id, project_id, status, revision, record_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
             ON CONFLICT(flow_id) DO UPDATE SET status = excluded.status, revision = excluded.revision, record_json = excluded.record_json, updated_at = excluded.updated_at",
            params![flow_id, project_id, status, revision, record_json, now],
        )?;
        Ok(())
    }

    /// A flow's SAP messages, oldest first (TypeScript `SapBus.listFlow`). A stored record that
    /// is not a JSON object is an error, not an empty message.
    pub fn list_sap_messages(&self, flow_id: &str) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT record_json FROM sap_messages WHERE flow_id = ?1 ORDER BY created_at, message_id",
        )?;
        let rows = stmt
            .query_map(params![flow_id], flow_record)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Stores a new SAP message, or replaces the state and record of one with its id.
    pub fn save_sap_message(
        &self,
        message: &Value,
        loop_hash: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "INSERT INTO sap_messages (message_id, flow_id, to_node, state, loop_hash, created_at, record_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (message_id) DO UPDATE SET state = excluded.state, record_json = excluded.record_json",
            params![
                message["id"].as_str(),
                message["flowId"].as_str(),
                message["to"].as_str(),
                message["state"].as_str(),
                loop_hash,
                message["createdAt"].as_str(),
                message.to_string(),
            ],
        )?;
        Ok(())
    }

    /// Rewrites the state and record of a stored SAP message.
    pub fn update_sap_message(&self, message: &Value) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE sap_messages SET state = ?2, record_json = ?3 WHERE message_id = ?1",
            params![
                message["id"].as_str(),
                message["state"].as_str(),
                message.to_string(),
            ],
        )?;
        Ok(())
    }

    /// How many messages of a flow share a loop fingerprint.
    pub fn count_sap_loop_repeats(
        &self,
        flow_id: &str,
        loop_hash: &str,
    ) -> Result<i64, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM sap_messages WHERE flow_id = ?1 AND loop_hash = ?2",
                params![flow_id, loop_hash],
                |r| r.get(0),
            )
            .map_err(Into::into)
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

    pub fn get_project_agent_config(
        &self,
        project_id: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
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
        let mut stmt = self
            .conn
            .prepare("SELECT flow_id FROM flow_runs WHERE status IN ('running', 'paused')")?;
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
            params![
                name,
                prompt,
                enabled_int,
                model_selection_json,
                now,
                automation_id
            ],
        )?;
        Ok(changed > 0)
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

    pub fn query_stats_raw_data(&self) -> Result<StatsRawData, SqliteStoreError> {
        let mut projects = Vec::new();
        if let Ok(mut stmt) = self
            .conn
            .prepare("SELECT project_id, kind, title, workspace_root FROM projection_projects")
        {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok(StatsProjectRow {
                    project_id: r.get(0)?,
                    kind: r.get(1)?,
                    title: r.get(2)?,
                    workspace_root: r.get(3)?,
                })
            }) {
                projects = rows.flatten().collect();
            }
        }

        let mut threads = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT thread_id, project_id, model_selection_json, created_at, updated_at
             FROM projection_threads",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok(StatsThreadRow {
                    thread_id: r.get(0)?,
                    project_id: r.get(1)?,
                    model_selection_json: r.get(2)?,
                    created_at: r.get(3)?,
                    updated_at: r.get(4)?,
                })
            }) {
                threads = rows.flatten().collect();
            }
        }

        let mut prompts = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT thread_id, created_at FROM projection_thread_messages WHERE role = 'user'",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok(StatsPromptRow {
                    thread_id: r.get(0)?,
                    created_at: r.get(1)?,
                })
            }) {
                prompts = rows.flatten().collect();
            }
        }

        let mut turns = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT pt.turn_id, pt.thread_id, pt.state, pt.requested_at, pt.completed_at, pt.started_at \
             FROM projection_turns pt \
             LEFT JOIN projection_threads th ON th.thread_id = pt.thread_id \
             WHERE COALESCE(th.creation_source, '') != 'provider_native'",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok(StatsTurnRow {
                    turn_id: r.get(0)?,
                    thread_id: r.get(1)?,
                    state: r.get(2)?,
                    requested_at: r.get(3)?,
                    completed_at: r.get(4)?,
                    started_at: r.get(5)?,
                })
            }) {
                turns = rows.flatten().collect();
            }
        }

        let mut sessions = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT thread_id, provider_name, status, updated_at FROM projection_thread_sessions",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok(StatsSessionRow {
                    thread_id: r.get(0)?,
                    provider_name: r.get(1)?,
                    status: r.get(2)?,
                    updated_at: r.get(3)?,
                })
            }) {
                sessions = rows.flatten().collect();
            }
        }

        Ok(StatsRawData {
            projects,
            threads,
            prompts,
            turns,
            sessions,
        })
    }

    // -----------------------------------------------------------------------
    // Thread Lineage, Rollback, Checkpoints & Pending Counts
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn update_thread_lineage(
        &self,
        thread_id: &str,
        is_pinned: Option<bool>,
        parent_thread_id: Option<&str>,
        fork_source_thread_id: Option<&str>,
        fork_source_message_id: Option<&str>,
        handoff_json: Option<&str>,
        creation_source: Option<&str>,
        source_thread_id: Option<&str>,
        source_turn_id: Option<&str>,
        updated_at: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE projection_threads SET
               is_pinned = COALESCE(?1, is_pinned),
               parent_thread_id = COALESCE(?2, parent_thread_id),
               fork_source_thread_id = COALESCE(?3, fork_source_thread_id),
               fork_source_message_id = COALESCE(?4, fork_source_message_id),
               handoff_json = COALESCE(?5, handoff_json),
               creation_source = COALESCE(?6, creation_source),
               source_thread_id = COALESCE(?7, source_thread_id),
               source_turn_id = COALESCE(?8, source_turn_id),
               updated_at = ?9
             WHERE thread_id = ?10",
            params![
                is_pinned.map(|b| if b { 1 } else { 0 }),
                parent_thread_id,
                fork_source_thread_id,
                fork_source_message_id,
                handoff_json,
                creation_source,
                source_thread_id,
                source_turn_id,
                updated_at,
                thread_id
            ],
        )?;
        Ok(())
    }

    /// Patches a thread's subagent identity and agent-gateway provenance; `None` keeps a field.
    #[allow(clippy::too_many_arguments)]
    pub fn update_thread_subagent_fields(
        &self,
        thread_id: &str,
        subagent_agent_id: Option<&str>,
        subagent_nickname: Option<&str>,
        subagent_role: Option<&str>,
        gateway_operation_id: Option<&str>,
        gateway_operation_index: Option<i64>,
        updated_at: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE projection_threads SET
               subagent_agent_id = COALESCE(?1, subagent_agent_id),
               subagent_nickname = COALESCE(?2, subagent_nickname),
               subagent_role = COALESCE(?3, subagent_role),
               gateway_operation_id = COALESCE(?4, gateway_operation_id),
               gateway_operation_index = COALESCE(?5, gateway_operation_index),
               updated_at = ?6
             WHERE thread_id = ?7",
            params![
                subagent_agent_id,
                subagent_nickname,
                subagent_role,
                gateway_operation_id,
                gateway_operation_index,
                updated_at,
                thread_id
            ],
        )?;
        Ok(())
    }

    /// Writes the given `projection_threads` columns of a live thread, and `updated_at` when
    /// it is set. Only columns in [`THREAD_METADATA_PATCH_COLUMNS`] are accepted, so the
    /// dynamic statement never names a column a caller supplied. Returns whether a row changed.
    pub fn patch_thread_columns(
        &self,
        thread_id: &str,
        patch: &[(&str, rusqlite::types::Value)],
        updated_at: Option<&str>,
    ) -> Result<bool, SqliteStoreError> {
        if patch.is_empty() && updated_at.is_none() {
            return Ok(false);
        }
        let mut assignments = Vec::with_capacity(patch.len() + 1);
        let mut values: Vec<rusqlite::types::Value> = Vec::with_capacity(patch.len() + 2);
        for (column, value) in patch {
            let Some(column) = THREAD_METADATA_PATCH_COLUMNS
                .iter()
                .find(|allowed| **allowed == *column)
            else {
                return Err(rusqlite::Error::InvalidColumnName((*column).to_string()).into());
            };
            values.push(value.clone());
            assignments.push(format!("{column} = ?{}", values.len()));
        }
        if let Some(at) = updated_at {
            values.push(rusqlite::types::Value::Text(at.to_string()));
            assignments.push(format!("updated_at = ?{}", values.len()));
        }
        values.push(rusqlite::types::Value::Text(thread_id.to_string()));
        let sql = format!(
            "UPDATE projection_threads SET {} WHERE thread_id = ?{} AND deleted_at IS NULL",
            assignments.join(", "),
            values.len()
        );
        let changed = self
            .conn
            .execute(&sql, rusqlite::params_from_iter(values.iter()))?;
        Ok(changed > 0)
    }

    /// Projects `thread.sidechat-activity-recorded`: the side chat's inactivity clock and
    /// `updated_at` move to `last_activity_at`.
    pub fn record_thread_sidechat_activity(
        &self,
        thread_id: &str,
        last_activity_at: &str,
    ) -> Result<bool, SqliteStoreError> {
        self.patch_thread_columns(
            thread_id,
            &[(
                "sidechat_last_activity_at",
                rusqlite::types::Value::Text(last_activity_at.to_string()),
            )],
            Some(last_activity_at),
        )
    }

    /// Projects `thread.sidechat-expired`.
    pub fn mark_thread_sidechat_expired(
        &self,
        thread_id: &str,
        expired_at: &str,
    ) -> Result<bool, SqliteStoreError> {
        self.patch_thread_columns(
            thread_id,
            &[(
                "sidechat_expired_at",
                rusqlite::types::Value::Text(expired_at.to_string()),
            )],
            Some(expired_at),
        )
    }

    /// Live, unarchived, unexpired side chats (forked or standalone): the threads the
    /// side-chat expiry reactor watches.
    pub fn list_active_sidechat_thread_ids(&self) -> Result<Vec<String>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT thread_id FROM projection_threads
             WHERE deleted_at IS NULL AND archived_at IS NULL AND sidechat_expired_at IS NULL
               AND ((sidechat_source_thread_id IS NOT NULL AND sidechat_source_thread_id <> '')
                    OR sidechat_context_json IS NOT NULL)",
        )?;
        let ids = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ids)
    }

    /// Live child threads of `parent_thread_id` created from `source_turn_id` (`None`: from
    /// no turn), the provider-native subagent budget of that turn.
    pub fn list_child_thread_ids_by_parent(
        &self,
        parent_thread_id: &str,
        source_turn_id: Option<&str>,
    ) -> Result<Vec<String>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT thread_id FROM projection_threads
             WHERE parent_thread_id = ?1
               AND ((?2 IS NULL AND source_turn_id IS NULL) OR source_turn_id = ?2)
               AND deleted_at IS NULL
             ORDER BY created_at, thread_id",
        )?;
        let ids = stmt
            .query_map(params![parent_thread_id, source_turn_id], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ids)
    }

    /// Whether a thread row exists, soft-deleted ones included.
    pub fn thread_exists_including_deleted(
        &self,
        thread_id: &str,
    ) -> Result<bool, SqliteStoreError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM projection_threads WHERE thread_id = ?1)",
            params![thread_id],
            |r| r.get::<_, bool>(0),
        )?)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_interaction(
        &self,
        thread: &str,
        turn: &str,
        kind: &str,
        request: &str,
        status: &str,
        decision: Option<&str>,
        command: Option<&str>,
    ) -> Result<bool, SqliteStoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let now = now_iso();
        let changed = match status {
            "pending" => tx.execute(
                "INSERT INTO projection_pending_interactions
                 (thread_id, turn_id, interaction_kind, request_id, status, created_at)
                 VALUES (?1,?2,?3,?4,'pending',?5)",
                params![thread, turn, kind, request, now],
            )?,
            "responding" => tx.execute(
                "UPDATE projection_pending_interactions SET status='responding', decision=?5,
                 response_command_id=?6, response_requested_at=?7
                 WHERE thread_id=?1 AND turn_id=?2 AND interaction_kind=?3 AND request_id=?4
                 AND status IN ('pending','retryable')",
                params![thread, turn, kind, request, decision, command, now],
            )?,
            "confirmed" | "uncertain" => tx.execute(
                "UPDATE projection_pending_interactions SET status=?5, resolved_at=?6
                 WHERE thread_id=?1 AND turn_id=?2 AND interaction_kind=?3 AND request_id=?4
                 AND status='responding'",
                params![thread, turn, kind, request, status, now],
            )?,
            _ => return Err(rusqlite::Error::InvalidQuery.into()),
        };
        if changed > 0 && matches!(status, "pending" | "responding") {
            tx.execute("UPDATE projection_threads SET
              pending_approval_count = (SELECT COUNT(*) FROM projection_pending_interactions
                WHERE thread_id=?1 AND interaction_kind='approval' AND status IN ('pending','retryable')),
              pending_user_input_count = (SELECT COUNT(*) FROM projection_pending_interactions
                WHERE thread_id=?1 AND interaction_kind='userInput' AND status IN ('pending','retryable')),
              updated_at=?2 WHERE thread_id=?1", params![thread,now])?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Whether a request has left the state in which it takes an answer.
    pub fn interaction_is_settled(
        &self,
        thread: &str,
        kind: &str,
        request: &str,
    ) -> Result<bool, SqliteStoreError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM projection_pending_interactions
             WHERE thread_id=?1 AND interaction_kind=?2 AND request_id=?3)
             AND NOT EXISTS (SELECT 1 FROM projection_pending_interactions
             WHERE thread_id=?1 AND interaction_kind=?2 AND request_id=?3
             AND status IN ('pending','retryable'))",
            params![thread, kind, request],
            |row| row.get(0),
        )?)
    }

    /// A lost provider pipe cannot answer any of its old requests. Never replay a decision.
    pub fn close_interactions(&self, owner: Option<(&str, &str)>) -> Result<(), SqliteStoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let (thread, turn) = owner.unzip();
        tx.execute(
            "UPDATE projection_pending_interactions SET
            status=CASE WHEN status='responding' THEN 'uncertain' ELSE 'confirmed' END,
            resolved_at=?3 WHERE (?1 IS NULL OR (thread_id=?1 AND turn_id=?2))
            AND status IN ('pending','responding','retryable')",
            params![thread, turn, now_iso()],
        )?;
        tx.execute("UPDATE projection_threads SET pending_approval_count=0,pending_user_input_count=0
            WHERE (?1 IS NULL OR thread_id=?1) AND (pending_approval_count>0 OR pending_user_input_count>0)
            AND EXISTS (SELECT 1 FROM projection_pending_interactions i
                WHERE i.thread_id=projection_threads.thread_id AND (?2 IS NULL OR i.turn_id=?2))
            AND NOT EXISTS (SELECT 1 FROM projection_pending_interactions i
                WHERE i.thread_id=projection_threads.thread_id AND i.status IN ('pending','retryable'))", [thread,turn])?;
        tx.commit()?;
        Ok(())
    }

    pub fn delete_thread_messages_by_ids(
        &self,
        thread_id: &str,
        message_ids: &[String],
    ) -> Result<usize, SqliteStoreError> {
        let mut total = 0usize;
        for mid in message_ids {
            total += self.conn.execute(
                "DELETE FROM projection_thread_messages WHERE thread_id = ?1 AND message_id = ?2",
                params![thread_id, mid],
            )?;
        }
        self.reopen_async_questions(thread_id)?;
        Ok(total)
    }

    pub fn delete_thread_turns_by_ids(
        &self,
        thread_id: &str,
        turn_ids: &[String],
    ) -> Result<usize, SqliteStoreError> {
        let mut total = 0usize;
        for tid in turn_ids {
            total += self.conn.execute(
                "DELETE FROM projection_turns WHERE thread_id = ?1 AND turn_id = ?2",
                params![thread_id, tid],
            )?;
            self.conn.execute(
                "DELETE FROM projection_thread_proposed_plans WHERE thread_id = ?1 AND turn_id = ?2",
                params![thread_id, tid],
            )?;
        }
        self.refresh_actionable_plan(thread_id)?;
        Ok(total)
    }

    pub fn delete_thread_activities_by_turn_ids(
        &self,
        thread_id: &str,
        turn_ids: &[String],
    ) -> Result<usize, SqliteStoreError> {
        let mut total = 0usize;
        for tid in turn_ids {
            total += self.conn.execute(
                "DELETE FROM projection_thread_activities WHERE thread_id = ?1 AND turn_id = ?2",
                params![thread_id, tid],
            )?;
        }
        Ok(total)
    }

    pub fn next_checkpoint_turn_count(&self, thread_id: &str) -> Result<i64, SqliteStoreError> {
        let max_count: Option<i64> = self
            .conn
            .query_row(
                "SELECT MAX(checkpoint_turn_count) FROM projection_turns WHERE thread_id = ?1",
                params![thread_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(max_count.unwrap_or(0) + 1)
    }

    pub fn get_thread_checkpoint_by_turn_count(
        &self,
        thread_id: &str,
        turn_count: i64,
    ) -> Result<Option<(String, String)>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT turn_id, checkpoint_ref FROM projection_turns
                 WHERE thread_id = ?1 AND checkpoint_turn_count = ?2 AND checkpoint_ref IS NOT NULL
                 LIMIT 1",
                params![thread_id, turn_count],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(Into::into)
    }

    /// The turns of a thread, each with the user message it was started for.
    pub fn turn_messages(
        &self,
        thread_id: &str,
    ) -> Result<Vec<(String, String)>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT turn_id, pending_message_id FROM projection_turns
             WHERE thread_id = ?1 AND turn_id IS NOT NULL AND pending_message_id IS NOT NULL",
        )?;
        let rows = stmt.query_map([thread_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The ids of these messages and of every turn they belong to or started.
    pub fn messages_and_turns(
        &self,
        thread_id: &str,
        messages: &[serde_json::Value],
    ) -> (Vec<String>, Vec<String>) {
        let ids = |field: &str| -> Vec<String> {
            let ids = messages.iter().filter_map(|m| m[field].as_str());
            ids.map(ToString::to_string).collect()
        };
        let message_ids = ids("id");
        let mut turn_ids = ids("turnId");
        for (turn, message) in self.turn_messages(thread_id).unwrap_or_default() {
            if message_ids.contains(&message) {
                turn_ids.push(turn);
            }
        }
        turn_ids.sort();
        turn_ids.dedup();
        (message_ids, turn_ids)
    }

    /// Takes messages out of a conversation with everything their turns did, and the provider
    /// session that knew them. `replace` saves what stands in their place. All of it happens or
    /// nothing does. Returns the ids of the removed messages and turns.
    pub fn roll_back_messages(
        &self,
        thread_id: &str,
        messages: &[serde_json::Value],
        replace: impl FnOnce(&Self) -> Result<(), SqliteStoreError>,
    ) -> Result<(Vec<String>, Vec<String>), SqliteStoreError> {
        let transaction = self.conn.unchecked_transaction()?;
        let (message_ids, turn_ids) = self.messages_and_turns(thread_id, messages);
        self.delete_thread_messages_by_ids(thread_id, &message_ids)?;
        self.delete_thread_turns_by_ids(thread_id, &turn_ids)?;
        self.delete_thread_activities_by_turn_ids(thread_id, &turn_ids)?;
        self.clear_provider_session_runtime(thread_id)?;
        replace(self)?;
        transaction.commit()?;
        Ok((message_ids, turn_ids))
    }

    /// After an undo a turn changes no files any more.
    pub fn clear_checkpoint_files(
        &self,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE projection_turns SET checkpoint_files_json = '[]'
             WHERE thread_id = ?1 AND turn_id = ?2",
            params![thread_id, turn_id],
        )?;
        Ok(())
    }

    pub fn delete_checkpoints_after(
        &self,
        thread_id: &str,
        turn_count: i64,
    ) -> Result<Vec<String>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT turn_id FROM projection_turns
             WHERE thread_id = ?1 AND checkpoint_turn_count > ?2 AND turn_id IS NOT NULL",
        )?;
        let removed: Vec<String> = stmt
            .query_map(params![thread_id, turn_count], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        self.conn.execute(
            "DELETE FROM projection_turns WHERE thread_id = ?1 AND checkpoint_turn_count > ?2",
            params![thread_id, turn_count],
        )?;
        Ok(removed)
    }

    // -----------------------------------------------------------------------
    // Managed Attachment Blobs (`managed_attachment_blobs`)
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn reserve_managed_attachment(
        &self,
        attachment_id: &str,
        owner_thread_id: &str,
        owner_kind: &str,
        owner_id: &str,
        kind: &str,
        original_name: &str,
        mime_type: &str,
        reserved_bytes: i64,
        relative_path: &str,
        staging_expires_at: &str,
    ) -> Result<(), SqliteStoreError> {
        let now = now_iso();
        self.conn.execute(
            "INSERT INTO managed_attachment_blobs (
               attachment_id, owner_thread_id, owner_kind, owner_id, kind,
               original_name, mime_type, reserved_bytes, size_bytes, sha256,
               relative_path, state, staging_expires_at, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, NULL, ?9, 'uploading', ?10, ?11, ?11)",
            params![
                attachment_id,
                owner_thread_id,
                owner_kind,
                owner_id,
                kind,
                original_name,
                mime_type,
                reserved_bytes,
                relative_path,
                staging_expires_at,
                now
            ],
        )?;
        Ok(())
    }

    pub fn finalize_managed_attachment(
        &self,
        attachment_id: &str,
        size_bytes: i64,
        sha256: &str,
        staging_expires_at: &str,
    ) -> Result<bool, SqliteStoreError> {
        let now = now_iso();
        let changed = self.conn.execute(
            "UPDATE managed_attachment_blobs
             SET size_bytes = ?1, sha256 = ?2, state = 'staged', staging_expires_at = ?3, updated_at = ?4
             WHERE attachment_id = ?5 AND state = 'uploading'",
            params![size_bytes, sha256, staging_expires_at, now, attachment_id],
        )?;
        Ok(changed > 0)
    }

    pub fn get_managed_attachment(
        &self,
        attachment_id: &str,
    ) -> Result<Option<ManagedAttachmentRow>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT attachment_id, owner_thread_id, owner_kind, owner_id, kind, original_name,
                        mime_type, reserved_bytes, size_bytes, sha256, relative_path, state,
                        staging_expires_at, claim_command_id, claim_message_id, claimed_at
                 FROM managed_attachment_blobs WHERE attachment_id = ?1 LIMIT 1",
                params![attachment_id],
                |r| {
                    Ok(ManagedAttachmentRow {
                        attachment_id: r.get(0)?,
                        owner_thread_id: r.get(1)?,
                        owner_kind: r.get(2)?,
                        owner_id: r.get(3)?,
                        kind: r.get(4)?,
                        original_name: r.get(5)?,
                        mime_type: r.get(6)?,
                        reserved_bytes: r.get(7)?,
                        size_bytes: r.get(8)?,
                        sha256: r.get(9)?,
                        relative_path: r.get(10)?,
                        state: r.get(11)?,
                        staging_expires_at: r.get(12)?,
                        claim_command_id: r.get(13)?,
                        claim_message_id: r.get(14)?,
                        claimed_at: r.get(15)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn claim_managed_attachments(
        &self,
        attachment_ids: &[String],
        claim_command_id: &str,
        claim_message_id: &str,
    ) -> Result<usize, SqliteStoreError> {
        let now = now_iso();
        let mut claimed = 0usize;
        for id in attachment_ids {
            claimed += self.conn.execute(
                "UPDATE managed_attachment_blobs
                 SET state = 'claimed', claim_command_id = ?1, claim_message_id = ?2, claimed_at = ?3, updated_at = ?3
                 WHERE attachment_id = ?4 AND state = 'staged'",
                params![claim_command_id, claim_message_id, now, id],
            )?;
        }
        Ok(claimed)
    }

    pub fn mark_managed_attachment_deleted(
        &self,
        attachment_id: &str,
        reason: &str,
    ) -> Result<bool, SqliteStoreError> {
        let now = now_iso();
        let changed = self.conn.execute(
            "UPDATE managed_attachment_blobs
             SET state = 'deleted', delete_reason = ?1, delete_requested_at = COALESCE(delete_requested_at, ?2), deleted_at = ?2, updated_at = ?2
             WHERE attachment_id = ?3 AND state IN ('uploading', 'staged', 'deleting')",
            params![reason, now, attachment_id],
        )?;
        Ok(changed > 0)
    }

    pub fn sum_reserved_attachment_bytes(
        &self,
        owner_thread_id: Option<&str>,
    ) -> Result<i64, SqliteStoreError> {
        let total: i64 = match owner_thread_id {
            Some(tid) => self.conn.query_row(
                "SELECT COALESCE(SUM(COALESCE(size_bytes, reserved_bytes)), 0)
                 FROM managed_attachment_blobs
                 WHERE owner_thread_id = ?1 AND state IN ('uploading', 'staged', 'claimed')",
                params![tid],
                |r| r.get(0),
            )?,
            None => self.conn.query_row(
                "SELECT COALESCE(SUM(COALESCE(size_bytes, reserved_bytes)), 0)
                 FROM managed_attachment_blobs
                 WHERE state IN ('uploading', 'staged', 'claimed')",
                [],
                |r| r.get(0),
            )?,
        };
        Ok(total.max(0))
    }

    // -----------------------------------------------------------------------
    // Git Handoff Operations (`git_handoff_operations`)
    // -----------------------------------------------------------------------

    pub fn upsert_git_handoff_operation(
        &self,
        command_id: &str,
        thread_id: &str,
        input_json: &str,
        phase: &str,
        result_json: Option<&str>,
    ) -> Result<(), SqliteStoreError> {
        let now = now_iso();
        self.conn.execute(
            "INSERT INTO git_handoff_operations (command_id, thread_id, input_json, phase, result_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
             ON CONFLICT(command_id) DO UPDATE SET
               phase = excluded.phase,
               result_json = COALESCE(excluded.result_json, git_handoff_operations.result_json),
               updated_at = excluded.updated_at",
            params![command_id, thread_id, input_json, phase, result_json, now],
        )?;
        Ok(())
    }

    /// The handoffs a server left in `phase`: command, thread, input and result. In `git_applied`
    /// the files moved while the thread still points at the old folder; in `pending` the result is
    /// the journal of what git was about to do. One the thread has moved on from since is not
    /// among them.
    #[allow(clippy::type_complexity)]
    pub fn git_handoffs_in(
        &self,
        phase: &str,
    ) -> Result<Vec<(String, String, String, String)>, SqliteStoreError> {
        let mut rows = self.conn.prepare(
            "SELECT command_id, thread_id, input_json, result_json FROM git_handoff_operations o
             WHERE phase = ?1 AND result_json IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM git_handoff_operations later
                 WHERE later.thread_id = o.thread_id AND later.rowid > o.rowid
                   AND later.phase IN ('git_applied', 'completed'))
             ORDER BY rowid",
        )?;
        let rows = rows.query_map([phase], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn get_git_handoff_operation(
        &self,
        command_id: &str,
    ) -> Result<Option<(String, String, Option<String>)>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT phase, input_json, result_json FROM git_handoff_operations WHERE command_id = ?1 LIMIT 1",
                params![command_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn provider_delivery_blockers(
        &self,
        thread_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT d.consumer_name, d.event_sequence, e.event_id, e.event_type, e.occurred_at,
                    d.thread_id, d.state, d.attempt_count, d.last_error, d.updated_at,
                    r.outcome, r.reconciled_at, r.reconciled_by, r.note
             FROM orchestration_event_deliveries d
             JOIN orchestration_events e ON e.sequence = d.event_sequence
             LEFT JOIN provider_delivery_reconciliations r ON r.reconciliation_id = (
                SELECT reconciliation_id FROM provider_delivery_reconciliations
                WHERE consumer_name = d.consumer_name AND event_sequence = d.event_sequence
                ORDER BY reconciled_at DESC, reconciliation_id DESC LIMIT 1
             )
             WHERE d.consumer_name = ?1 AND d.state IN ('dead', 'uncertain')
               AND (?2 IS NULL OR d.thread_id = ?2)
             ORDER BY d.event_sequence LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![PROVIDER_CONSUMER, thread_id, limit.clamp(1, 100)],
            |r| {
                Ok(json!({
                    "consumerName": r.get::<_, String>(0)?,
                    "eventSequence": r.get::<_, i64>(1)?,
                    "eventId": r.get::<_, String>(2)?,
                    "eventType": r.get::<_, String>(3)?,
                    "occurredAt": r.get::<_, String>(4)?,
                    "threadId": r.get::<_, String>(5)?,
                    "state": r.get::<_, String>(6)?,
                    "attemptCount": r.get::<_, i64>(7)?,
                    "lastError": r.get::<_, Option<String>>(8)?,
                    "updatedAt": r.get::<_, String>(9)?,
                    "lastReconciliationOutcome": r.get::<_, Option<String>>(10)?,
                    "lastReconciledAt": r.get::<_, Option<String>>(11)?,
                    "lastReconciledBy": r.get::<_, Option<String>>(12)?,
                    "lastReconciliationNote": r.get::<_, Option<String>>(13)?,
                }))
            },
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn record_provider_delivery_reconciliation(
        &self,
        reconciliation_id: &str,
        event_sequence: i64,
        thread_id: &str,
        expected_state: &str,
        outcome: &str,
        reconciled_by: &str,
        note: Option<&str>,
    ) -> Result<Option<Value>, SqliteStoreError> {
        let now = now_iso();
        let next = if outcome == "safe_retry" {
            "retry"
        } else {
            "succeeded"
        };
        let tx = self.conn.unchecked_transaction()?;
        let changed = tx.execute(
            "UPDATE orchestration_event_deliveries
             SET state = ?1, updated_at = ?2, claim_owner = NULL, claimed_at = NULL,
                 claim_expires_at = NULL, completed_at = CASE WHEN ?1 = 'retry' THEN NULL ELSE ?2 END
             WHERE consumer_name = ?3 AND event_sequence = ?4 AND thread_id = ?5
               AND state = ?6 AND state IN ('dead', 'uncertain')",
            params![next, now, PROVIDER_CONSUMER, event_sequence, thread_id, expected_state],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        tx.execute(
            "INSERT INTO provider_delivery_reconciliations
               (reconciliation_id, consumer_name, event_sequence, thread_id, previous_state, outcome, reconciled_by, note, reconciled_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![reconciliation_id, PROVIDER_CONSUMER, event_sequence, thread_id,
                    expected_state, outcome, reconciled_by, note, now],
        )?;
        tx.commit()?;
        Ok(Some(json!({
            "eventSequence": event_sequence, "threadId": thread_id, "outcome": outcome,
            "state": next, "reconciledAt": now,
        })))
    }
}

const PROVIDER_CONSUMER: &str = "provider-command-reactor.v1";

#[derive(Debug, Clone)]
pub struct ManagedAttachmentRow {
    pub attachment_id: String,
    pub owner_thread_id: String,
    pub owner_kind: String,
    pub owner_id: String,
    pub kind: String,
    pub original_name: String,
    pub mime_type: String,
    pub reserved_bytes: i64,
    pub size_bytes: Option<i64>,
    pub sha256: Option<String>,
    pub relative_path: String,
    pub state: String,
    pub staging_expires_at: Option<String>,
    pub claim_command_id: Option<String>,
    pub claim_message_id: Option<String>,
    pub claimed_at: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct StatsRawData {
    pub projects: Vec<StatsProjectRow>,
    pub threads: Vec<StatsThreadRow>,
    pub prompts: Vec<StatsPromptRow>,
    pub turns: Vec<StatsTurnRow>,
    pub sessions: Vec<StatsSessionRow>,
}

#[derive(Debug, Clone)]
pub struct StatsProjectRow {
    pub project_id: String,
    pub kind: String,
    pub title: String,
    pub workspace_root: String,
}

#[derive(Debug, Clone)]
pub struct StatsThreadRow {
    pub thread_id: String,
    pub project_id: String,
    pub model_selection_json: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct StatsPromptRow {
    pub thread_id: String,
    pub created_at: String,
}

#[derive(Debug, Clone)]
pub struct StatsTurnRow {
    pub turn_id: String,
    pub thread_id: String,
    pub state: String,
    pub requested_at: String,
    pub completed_at: Option<String>,
    pub started_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StatsSessionRow {
    pub thread_id: String,
    pub provider_name: Option<String>,
    pub status: String,
    pub updated_at: String,
}

const TODO_COLUMNS: &str = "todo_id, title, notes, priority, project_id, due_date, thread_id,
    delegation_base_turn_id, linked_at, completed_at, created_at, updated_at, owner_client_id";

/// How many activities of a thread the web client keeps (`MAX_THREAD_ACTIVITIES`).
const CLIENT_ACTIVITY_WINDOW: usize = 2_000;

/// ACP tools report their output as `rawOutput.output` and again as one text block in
/// `content`. Views read the first, so the second only makes the payload twice as large.
fn drop_repeated_tool_output(payload: &mut Value) {
    let Some(data) = payload.get_mut("data").and_then(Value::as_object_mut) else {
        return;
    };
    let repeated = match (
        data.get("rawOutput")
            .and_then(|raw| raw.get("output"))
            .and_then(Value::as_str),
        data.get("content")
            .and_then(Value::as_array)
            .map(Vec::as_slice),
    ) {
        (Some(output), Some([block])) => {
            block["type"] == "content"
                && block["content"]["type"] == "text"
                && block["content"]["text"].as_str() == Some(output)
        }
        _ => false,
    };
    if repeated {
        data.remove("content");
    }
}

fn todo_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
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
}

#[cfg(test)]
mod subagent_thread_tests {
    use crate::SqliteStore;

    #[test]
    fn snapshots_preserve_legacy_pending_requests_and_nullable_shell_clocks() {
        let db = store_with_thread("t");
        let shell = db.get_thread_shell_json("t").unwrap().unwrap();
        for key in ["goalStartedAt", "goalPausedAt"] {
            assert_eq!(shell.get(key), Some(&serde_json::Value::Null));
        }
        let detail = db.get_thread_json("t").unwrap().unwrap();
        assert_eq!(detail["pendingInteractions"], serde_json::json!([]));
        assert!(detail.get("goalStartedAt").is_none());
        db.insert_thread_activity(
            "a", "t", None, "approval", "approval.requested", "Confirm",
            r#"{"requestId":"r"}"#, None, "2026-12-20T00:00:00Z",
        ).unwrap();
        let legacy = db.get_thread_json("t").unwrap().unwrap();
        assert!(legacy.get("pendingInteractions").is_none());
        assert_eq!(legacy["activities"][0]["payload"]["requestId"], "r");
    }

    #[test]
    fn the_client_gets_whole_recent_turns_and_every_request_of_a_long_thread() {
        let db = store_with_thread("t");
        let add = |n: i64, turn: &str, kind: &str, payload: &str| {
            db.insert_thread_activity(
                &format!("a{n}"),
                "t",
                Some(turn),
                "tool",
                kind,
                "x",
                payload,
                Some(n),
                "2026-12-20T00:00:00Z",
            )
            .unwrap();
        };
        add(0, "old", "approval.requested", r#"{"requestId":"r"}"#);
        for n in 1..1_000 {
            add(n, "old", "tool.completed", "{}");
        }
        let twice = r#"{"data":{"rawOutput":{"output":"o"},"content":[{"type":"content","content":{"type":"text","text":"o"}}]}}"#;
        for n in 1_000..2_500 {
            add(n, "new", "tool.completed", twice);
        }
        let ids = |thread: serde_json::Value| -> Vec<String> {
            thread["activities"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a["id"].as_str().unwrap().to_string())
                .collect()
        };
        let client = db.get_thread_client_json("t").unwrap().unwrap();
        // The newest 2,000 begin inside "old", so that turn goes; its request stays.
        assert!(client["activities"][1]["payload"]["data"]
            .get("content")
            .is_none());
        assert_eq!(
            client["activities"][1]["payload"]["data"]["rawOutput"]["output"],
            "o"
        );
        let kept = ids(client);
        assert_eq!(
            (kept.len(), kept[0].as_str(), kept[1].as_str()),
            (1_501, "a0", "a1000")
        );
        // Everyone else still reads the whole thread.
        let full = db.get_thread_json("t").unwrap().unwrap();
        assert!(full["activities"][2_000]["payload"]["data"]
            .get("content")
            .is_some());
        assert_eq!(ids(full).len(), 2_500);
    }

    #[test]
    fn a_sleeping_agent_is_remembered_until_it_wakes() {
        let db = store_with_thread("t");
        for at in ["2026-12-20T00:00:00Z", "2026-12-21T00:00:00Z"] {
            db.record_hibernation("t", "claudeAgent", "idle", at).unwrap();
        }
        let row = ("t".into(), "claudeAgent".into(), "2026-12-21T00:00:00Z".into());
        assert_eq!(db.hibernated_agents().unwrap(), [row]);
        assert!(db.threads_with_pending_flow_messages().unwrap().is_empty());
        assert!(db.remove_hibernation("t").unwrap());
        assert!(!db.remove_hibernation("t").unwrap());
    }

    fn store_with_thread(thread_id: &str) -> SqliteStore {
        let store = SqliteStore::open_in_memory().expect("open");
        store.run_migrations().expect("migrate");
        store
            .upsert_thread(
                thread_id,
                "p-1",
                "Child",
                r#"{"provider":"codex","model":"gpt-5.4"}"#,
                "full-access",
                "default",
                None,
                None,
                "local",
                "2026-01-01T00:00:00.000Z",
                "2026-01-01T00:00:00.000Z",
            )
            .expect("thread");
        store
    }

    #[test]
    fn a_user_message_belongs_to_the_turn_started_for_it() {
        let store = store_with_thread("t");
        let at = "2026-01-01T00:00:00.000Z";
        for (id, role) in [("asked", "user"), ("waiting", "user"), ("reply", "assistant")] {
            store
                .upsert_thread_message_full(
                    "t", id, None, role, id, false, None, None, None, "native", None, None, at, at,
                )
                .unwrap();
        }
        for (turn, message) in [("turn-1", "asked"), ("turn-2", "asked"), ("turn-3", "reply")] {
            store
                .upsert_projection_turn(
                    "t", turn, Some(message), None, "running", at, None, None, None, None, None, "[]",
                )
                .unwrap();
        }
        let messages = store.list_thread_messages_json("t").unwrap();
        let turns: Vec<_> = messages.iter().map(|m| m["turnId"].as_str()).collect();
        assert_eq!(turns, [Some("turn-2"), None, None]);
        let asked = store.thread_message_json("t", "asked").unwrap().unwrap();
        assert_eq!(asked["text"], "asked");
        assert_eq!(asked["turnId"], "turn-2");
        assert!(store.thread_message_json("t", "gone").unwrap().is_none());
    }

    #[test]
    fn thread_rows_return_subagent_and_gateway_columns() {
        let store = store_with_thread("subagent:t-1:child");
        let shell = store
            .get_thread_shell_json("subagent:t-1:child")
            .unwrap()
            .unwrap();
        for key in [
            "gatewayOperationId",
            "gatewayOperationIndex",
            "subagentAgentId",
            "subagentNickname",
            "subagentRole",
        ] {
            assert!(shell[key].is_null(), "{key} defaults to null");
        }
        store
            .update_thread_lineage(
                "subagent:t-1:child",
                None,
                Some("t-1"),
                None,
                None,
                None,
                Some("provider_native"),
                Some("t-1"),
                Some("turn-1"),
                "2026-01-01T00:00:01.000Z",
            )
            .unwrap();
        store
            .update_thread_subagent_fields(
                "subagent:t-1:child",
                Some("agent-1"),
                Some("Locke"),
                Some("explorer"),
                Some("op-1"),
                Some(2),
                "2026-01-01T00:00:01.000Z",
            )
            .unwrap();
        // `None` keeps what is stored.
        store
            .update_thread_subagent_fields(
                "subagent:t-1:child",
                None,
                None,
                Some("worker"),
                None,
                None,
                "2026-01-01T00:00:02.000Z",
            )
            .unwrap();
        let detail = store
            .get_thread_json("subagent:t-1:child")
            .unwrap()
            .unwrap();
        assert_eq!(detail["parentThreadId"], "t-1");
        assert_eq!(detail["creationSource"], "provider_native");
        assert_eq!(detail["sourceTurnId"], "turn-1");
        assert_eq!(detail["subagentAgentId"], "agent-1");
        assert_eq!(detail["subagentNickname"], "Locke");
        assert_eq!(detail["subagentRole"], "worker");
        assert_eq!(detail["gatewayOperationId"], "op-1");
        assert_eq!(detail["gatewayOperationIndex"], 2);

        assert_eq!(
            store
                .list_child_thread_ids_by_parent("t-1", Some("turn-1"))
                .unwrap(),
            vec!["subagent:t-1:child".to_string()]
        );
        assert!(store
            .list_child_thread_ids_by_parent("t-1", Some("turn-2"))
            .unwrap()
            .is_empty());
        assert!(store
            .list_child_thread_ids_by_parent("t-1", None)
            .unwrap()
            .is_empty());

        assert!(store.soft_delete_thread("subagent:t-1:child").unwrap());
        assert!(store
            .get_thread_shell_json("subagent:t-1:child")
            .unwrap()
            .is_none());
        assert!(store
            .thread_exists_including_deleted("subagent:t-1:child")
            .unwrap());
        assert!(!store.thread_exists_including_deleted("missing").unwrap());
        assert!(store
            .list_child_thread_ids_by_parent("t-1", Some("turn-1"))
            .unwrap()
            .is_empty());
    }
}
