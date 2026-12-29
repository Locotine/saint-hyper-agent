//! TypeScript `agentGateway/delegatedAttachments.ts`: a Hub worker's first message carries the
//! attachments of the original human messages it was delegated from, as server-owned copies.
//!
//! A copy's id is a digest of the dispatch and its source, so a retried dispatch reuses the
//! copy it already staged instead of making another.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::Digest as _;

use crate::AppState;

/// TypeScript `PROVIDER_SEND_TURN_MAX_ATTACHMENTS`.
const MAX_ATTACHMENTS: usize = 8;
/// TypeScript `PROVIDER_SEND_TURN_MAX_IMAGE_BYTES`.
const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
/// TypeScript `PROVIDER_SEND_TURN_MAX_FILE_BYTES`.
const MAX_FILE_BYTES: u64 = crate::http_native::MAX_ATTACHMENT_FILE_BYTES as u64;
/// TypeScript `LOCAL_LOOPBACK_ATTACHMENT_PRINCIPAL`.
const OWNER: &str = "local-loopback";

fn unavailable(attachment_id: &str) -> String {
    format!("Attachment '{attachment_id}' is unavailable for delegation. Reattach it and retry.")
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(bytes))
}

/// A source attachment, its metadata and bytes.
struct Loaded {
    source_thread_id: String,
    source_message_id: String,
    attachment: Value,
    bytes: Option<Vec<u8>>,
}

/// Reads an attachment file that must stay inside the attachments directory and match its
/// recorded size and hash.
fn read_binary(
    attachments_dir: &Path,
    path: Option<PathBuf>,
    attachment: &Value,
    expected_hash: Option<&str>,
) -> Result<Vec<u8>, String> {
    let id = attachment["id"].as_str().unwrap_or_default();
    let path = path.ok_or_else(|| unavailable(id))?;
    let root = attachments_dir
        .canonicalize()
        .map_err(|_| unavailable(id))?;
    let real = path.canonicalize().map_err(|_| unavailable(id))?;
    if !real.starts_with(&root) {
        return Err(unavailable(id));
    }
    let limit = if attachment["type"] == "image" {
        MAX_IMAGE_BYTES
    } else {
        MAX_FILE_BYTES
    };
    let size = attachment["sizeBytes"].as_u64();
    let meta = std::fs::metadata(&real).map_err(|_| unavailable(id))?;
    if !meta.is_file() || Some(meta.len()) != size || meta.len() == 0 || meta.len() > limit {
        return Err(unavailable(id));
    }
    let bytes = std::fs::read(&real).map_err(|_| unavailable(id))?;
    if Some(bytes.len() as u64) != size
        || bytes.is_empty()
        || expected_hash.is_some_and(|hash| sha256_hex(&bytes) != hash)
    {
        return Err(unavailable(id));
    }
    Ok(bytes)
}

/// The public attachment of a stored blob (TypeScript `attachmentFromBlob`).
fn from_blob(blob: &saint_sqlite::repo::ManagedAttachmentRow) -> Result<Value, String> {
    let size = blob
        .size_bytes
        .filter(|_| blob.kind == "file" || blob.kind == "image")
        .ok_or_else(|| unavailable(&blob.attachment_id))?;
    Ok(json!({
        "type": blob.kind,
        "id": blob.attachment_id,
        "name": blob.original_name,
        "mimeType": blob.mime_type,
        "sizeBytes": size,
    }))
}

fn blob(
    state: &AppState,
    id: &str,
) -> Result<Option<saint_sqlite::repo::ManagedAttachmentRow>, String> {
    let db = state.db.as_ref().ok_or("Saint database is unavailable.")?;
    let db = db.lock().map_err(|_| "Saint database lock is poisoned.")?;
    db.get_managed_attachment(id).map_err(|e| e.to_string())
}

fn load(
    state: &AppState,
    thread_id: &str,
    message_id: &str,
    attachment: &Value,
) -> Result<Loaded, String> {
    let loaded = |attachment: Value, bytes| Loaded {
        source_thread_id: thread_id.to_string(),
        source_message_id: message_id.to_string(),
        attachment,
        bytes,
    };
    if attachment["type"] == "assistant-selection" {
        return Ok(loaded(attachment.clone(), None));
    }
    let id = attachment["id"].as_str().unwrap_or_default();
    let dir = &state.config.attachments_dir;
    if id.starts_with("att_v2_") {
        let found = blob(state, id)?.filter(|b| {
            b.state == "claimed"
                && b.owner_thread_id == thread_id
                && b.claim_message_id.as_deref() == Some(message_id)
                && attachment["type"].as_str() == Some(b.kind.as_str())
                && b.sha256.is_some()
        });
        let found = found.ok_or_else(|| unavailable(id))?;
        let public = from_blob(&found)?;
        let bytes = read_binary(
            dir,
            Some(dir.join(&found.relative_path)),
            &public,
            found.sha256.as_deref(),
        )?;
        return Ok(loaded(public, Some(bytes)));
    }
    let path = crate::rpc::orchestration::find_attachment_path(dir, id);
    let bytes = read_binary(dir, path, attachment, None)?;
    Ok(loaded(attachment.clone(), Some(bytes)))
}

/// TypeScript `cloneIdentity`.
fn clone_id(
    dispatch_key: &str,
    target_thread: &str,
    target_message: &str,
    source: &Loaded,
) -> String {
    let identity = Value::Array(vec![
        json!(dispatch_key),
        json!(target_thread),
        json!(target_message),
        json!(source.source_thread_id),
        json!(source.source_message_id),
        source.attachment["id"].clone(),
    ])
    .to_string();
    format!("att_v2_{}", &sha256_hex(identity.as_bytes())[..32])
}

/// Stages one server-owned copy for the target message, or verifies the one already staged.
fn stage(
    state: &AppState,
    dispatch_key: &str,
    target_thread: &str,
    target_message: &str,
    source: &Loaded,
    bytes: &[u8],
) -> Result<Value, String> {
    let id = clone_id(dispatch_key, target_thread, target_message, source);
    let dir = &state.config.attachments_dir;
    let hash = sha256_hex(bytes);
    if let Some(existing) = blob(state, &id)?.filter(|b| {
        b.owner_thread_id == target_thread
            && b.owner_kind == OWNER
            && b.owner_id == OWNER
            && b.state != "deleted"
    }) {
        if (existing.state == "claimed"
            && existing.claim_message_id.as_deref() != Some(target_message))
            || source.attachment["type"].as_str() != Some(existing.kind.as_str())
            || existing.size_bytes != Some(bytes.len() as i64)
            || existing.sha256.as_deref() != Some(hash.as_str())
        {
            return Err(unavailable(&id));
        }
        let public = from_blob(&existing)?;
        read_binary(
            dir,
            Some(dir.join(&existing.relative_path)),
            &public,
            existing.sha256.as_deref(),
        )?;
        return Ok(public);
    }
    let name = source.attachment["name"].as_str().unwrap_or("attachment");
    let mime = source.attachment["mimeType"]
        .as_str()
        .unwrap_or("application/octet-stream");
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty() && e.len() <= 16 && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_default();
    let shard = &id["att_v2_".len().."att_v2_".len() + 2];
    let relative = format!("objects/{shard}/{id}{ext}");
    let target = dir.join(&relative);
    let staging_dir = dir.join(".staging");
    std::fs::create_dir_all(target.parent().unwrap_or(dir)).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&staging_dir).map_err(|e| e.to_string())?;
    let expires = (chrono::Utc::now() + chrono::Duration::hours(24))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let kind = source.attachment["type"].as_str().unwrap_or("file");
    {
        let db = state.db.as_ref().ok_or("Saint database is unavailable.")?;
        let db = db.lock().map_err(|_| "Saint database lock is poisoned.")?;
        db.reserve_managed_attachment(
            &id,
            target_thread,
            OWNER,
            OWNER,
            kind,
            name,
            mime,
            bytes.len() as i64,
            &relative,
            &expires,
        )
        .map_err(|e| e.to_string())?;
    }
    let stage_path = staging_dir.join(format!("{id}.part"));
    let written =
        std::fs::write(&stage_path, bytes).and_then(|()| std::fs::rename(&stage_path, &target));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&stage_path);
        return Err(format!("Failed to stage attachment: {error}"));
    }
    {
        let db = state.db.as_ref().ok_or("Saint database is unavailable.")?;
        let db = db.lock().map_err(|_| "Saint database lock is poisoned.")?;
        db.finalize_managed_attachment(&id, bytes.len() as i64, &hash, &expires)
            .map_err(|e| e.to_string())?;
    }
    Ok(json!({
        "type": kind,
        "id": id,
        "name": name,
        "mimeType": mime,
        "sizeBytes": bytes.len(),
    }))
}

/// TypeScript `cloneDelegatedAttachments`. Source messages were resolved and authorized by the
/// Hub routing service.
pub(super) fn clone_delegated_attachments(
    state: &AppState,
    source_messages: &[Value],
    target_thread: &str,
    target_message: &str,
    dispatch_key: &str,
) -> Result<Vec<Value>, String> {
    let sources: Vec<(&str, &str, &Value)> = source_messages
        .iter()
        .flat_map(|message| {
            let thread = message["threadId"].as_str().unwrap_or_default();
            let id = message["messageId"].as_str().unwrap_or_default();
            message["attachments"]
                .as_array()
                .into_iter()
                .flatten()
                .map(move |attachment| (thread, id, attachment))
        })
        .collect();
    if sources.len() > MAX_ATTACHMENTS {
        return Err(
            "Delegation exceeds the attachment limit. Select fewer source messages.".into(),
        );
    }
    let loaded = sources
        .iter()
        .map(|(thread, message, attachment)| load(state, thread, message, attachment))
        .collect::<Result<Vec<_>, _>>()?;
    loaded
        .iter()
        .map(|entry| match &entry.bytes {
            None => Ok(entry.attachment.clone()),
            Some(bytes) => stage(
                state,
                dispatch_key,
                target_thread,
                target_message,
                entry,
                bytes,
            ),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_are_staged_once_per_dispatch() {
        let (state, tmp) = crate::rpc::features::tests::test_state();
        let dir = &state.config.attachments_dir;
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("legacy-1.txt"), b"hello").unwrap();
        let sources = vec![json!({
            "threadId": "coord", "messageId": "m-1",
            "attachments": [
                { "type": "file", "id": "legacy-1", "name": "notes.txt", "mimeType": "text/plain", "sizeBytes": 5 },
                { "type": "assistant-selection", "id": "sel", "text": "quoted" },
            ],
        })];
        let first =
            clone_delegated_attachments(&state, &sources, "worker", "msg", "hub-work:1").unwrap();
        assert_eq!(first.len(), 2);
        let id = first[0]["id"].as_str().unwrap();
        assert!(id.starts_with("att_v2_"));
        assert_eq!(first[0]["sizeBytes"], 5);
        assert_eq!(first[1]["type"], "assistant-selection");
        let again =
            clone_delegated_attachments(&state, &sources, "worker", "msg", "hub-work:1").unwrap();
        assert_eq!(again[0]["id"], first[0]["id"]);
        let stored = blob(&state, id).unwrap().unwrap();
        assert_eq!(stored.state, "staged");
        assert_eq!(
            std::fs::read(dir.join(&stored.relative_path)).unwrap(),
            b"hello"
        );

        let mut wrong = sources.clone();
        wrong[0]["attachments"][0]["sizeBytes"] = json!(6);
        assert_eq!(
            clone_delegated_attachments(&state, &wrong, "worker", "msg", "hub-work:1").unwrap_err(),
            "Attachment 'legacy-1' is unavailable for delegation. Reattach it and retry."
        );
        let many = vec![
            json!({ "threadId": "c", "messageId": "m", "attachments": vec![json!({ "type": "assistant-selection" }); 9] }),
        ];
        assert_eq!(
            clone_delegated_attachments(&state, &many, "w", "m", "k").unwrap_err(),
            "Delegation exceeds the attachment limit. Select fewer source messages."
        );
        let _ = std::fs::remove_dir_all(tmp);
    }
}
