//! The Library page (`library.*`): pictures, PDFs and other files of every chat in one list.
//! Nothing is stored for it. A file is in the list because a message has it attached or an
//! agent's reply links to it, and it is still on this computer.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};

use regex::Regex;
use saint_sqlite::repo_file_library::LibraryMessage;
use serde_json::{json, Value};

use crate::{cyber_security::percent_decode, rpc_ws::RpcError, AppState};

const DEFAULT_LIMIT: usize = 60;
const MAX_LIMIT: usize = 200;
/// Messages read at once, so the database is free for running chats in between.
const CHUNK: usize = 500;
/// Chunks one request reads. The page asks on from there.
const MAX_CHUNKS: usize = 20;

/// A Markdown link or picture, or a path written as code.
static MENTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\]\(\s*(?:<([^<>\n]+)>|([^()\s]*(?:\([^()\s]*\)[^()\s]*)*))|`([^`\n]+)`"#)
        .expect("valid pattern")
});

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Image,
    Pdf,
    File,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Pdf => "pdf",
            Self::File => "file",
        }
    }

    fn of(path: &Path) -> Self {
        let extension = extension(path);
        if crate::client_access::is_supported_local_image_path(path) {
            Self::Image
        } else if extension == "pdf" {
            Self::Pdf
        } else {
            Self::File
        }
    }
}

fn extension(path: &Path) -> String {
    let extension = path.extension().and_then(|e| e.to_str());
    extension.unwrap_or_default().to_ascii_lowercase()
}

/// Whether a file a reply links to is a result to keep. Replies link to source code all the time.
fn is_result(path: &Path) -> bool {
    Kind::of(path) != Kind::File
        || matches!(
            extension(path).as_str(),
            "csv" | "doc" | "docx" | "html" | "htm" | "md" | "mp3" | "mp4" | "odt" | "ppt"
                | "pptx" | "rtf" | "tsv" | "webm" | "wav" | "xls" | "xlsx" | "zip"
        )
}

/// The local file a link or a piece of code names.
fn local_path(target: &str, is_link: bool, folder: Option<&Path>) -> Option<PathBuf> {
    let target = target.trim();
    let mut path = if is_link {
        let target = target.split(['#', '?']).next()?;
        percent_decode(target.strip_prefix("file://").unwrap_or(target))
    } else {
        target.to_string()
    };
    path = crate::http_native::normalize_local_preview_path(&path);
    // A web address, not a drive.
    if path.contains("://") || path.starts_with("//") || path.starts_with("\\\\") {
        return None;
    }
    let path = PathBuf::from(path);
    if !is_result(&path) {
        return None;
    }
    let path = if path.is_absolute() {
        path
    } else {
        folder?.join(path)
    };
    Some(crate::client_access::canonicalize_path(&path))
}

/// What makes two mentions the same file.
fn identity(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        path.to_lowercase()
    } else {
        path
    }
}

struct Query {
    kind: Option<String>,
    search: String,
}

impl Query {
    fn wants(&self, kind: Kind, name: &str, message: &LibraryMessage) -> bool {
        let has = |text: &str| text.to_lowercase().contains(&self.search);
        self.kind
            .as_deref()
            .map_or(true, |wanted| wanted == kind.name())
            && (self.search.is_empty() || has(name) || has(&message.thread_title))
    }
}

/// The files of one message that are still there.
fn files_of(
    message: &LibraryMessage,
    query: &Query,
    attachments_dir: &Path,
    seen: &mut HashSet<String>,
) -> Vec<Value> {
    let mut files = Vec::new();
    let mut add = |id: String, kind: Kind, name: &str, size: u64, place: (&str, &str)| {
        if !seen.insert(id.clone()) {
            return;
        }
        files.push(json!({
            "id": id, "kind": kind.name(), "name": name, "sizeBytes": size,
            "origin": if message.from_user { "user" } else { "agent" },
            place.0: place.1,
            "folder": message.folder,
            "threadId": message.thread_id,
            "threadTitle": message.thread_title,
            "projectId": message.project_id,
            "messageId": message.message_id,
            "createdAt": message.created_at,
        }));
    };
    let attached = message.attachments_json.as_deref().unwrap_or("[]");
    let attached: Vec<Value> = serde_json::from_str(attached).unwrap_or_default();
    for attachment in &attached {
        let (Some(id), Some(name)) = (attachment["id"].as_str(), attachment["name"].as_str())
        else {
            continue;
        };
        let mime = attachment["mimeType"].as_str().unwrap_or_default();
        let kind = if attachment["type"] == "image" || mime.starts_with("image/") {
            Kind::Image
        } else if mime == "application/pdf" {
            Kind::Pdf
        } else {
            Kind::of(Path::new(name))
        };
        if !query.wants(kind, name, message) {
            continue;
        }
        let file = crate::rpc::orchestration::find_attachment_path(attachments_dir, id);
        if let Some(about) = file.and_then(|file| std::fs::metadata(file).ok()) {
            add(id.to_string(), kind, name, about.len(), ("attachmentId", id));
        }
    }
    let folder = message.folder.as_deref().map(Path::new);
    for mention in MENTION.captures_iter(&message.text) {
        let link = mention.get(1).or_else(|| mention.get(2));
        let Some(target) = link.or_else(|| mention.get(3)) else {
            continue;
        };
        let Some(path) = local_path(target.as_str(), link.is_some(), folder) else {
            continue;
        };
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let kind = Kind::of(&path);
        if !query.wants(kind, &name, message) {
            continue;
        }
        let about = std::fs::metadata(&path).ok().filter(std::fs::Metadata::is_file);
        if let (Some(about), Some(shown)) = (about, path.to_str()) {
            add(identity(&path), kind, &name, about.len(), ("path", shown));
        }
    }
    files
}

fn list(state: &AppState, payload: &Value) -> Result<Value, RpcError> {
    let query = Query {
        kind: payload["kind"].as_str().map(str::to_string),
        search: payload["search"].as_str().unwrap_or_default().trim().to_lowercase(),
    };
    let limit = payload["limit"].as_u64().map_or(DEFAULT_LIMIT, |limit| {
        usize::try_from(limit).unwrap_or(MAX_LIMIT).clamp(1, MAX_LIMIT)
    });
    let mut before = payload["cursor"].as_i64();
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    let unavailable = || RpcError::new("Saint database is unavailable.");
    for _ in 0..MAX_CHUNKS {
        let messages = {
            let db = state.db.as_ref().ok_or_else(unavailable)?;
            let db = db.lock().map_err(|_| unavailable())?;
            db.file_library_messages(before, CHUNK)
                .map_err(|error| RpcError::new(error.to_string()))?
        };
        let last = messages.len() < CHUNK;
        for message in &messages {
            before = Some(message.row);
            items.extend(files_of(message, &query, &state.config.attachments_dir, &mut seen));
            // Whole messages only: the cursor stands between two of them.
            if items.len() >= limit {
                return Ok(json!({ "items": items, "nextCursor": before }));
            }
        }
        if last {
            return Ok(json!({ "items": items, "nextCursor": null }));
        }
    }
    Ok(json!({ "items": items, "nextCursor": before }))
}

pub async fn handle(
    state: &Arc<AppState>,
    method: &str,
    payload: Value,
) -> Result<Value, RpcError> {
    if method != "library.list" {
        return Err(RpcError::with_code(
            format!("Unsupported feature RPC: {method}"),
            "METHOD_NOT_FOUND",
        ));
    }
    let state = state.clone();
    tokio::task::spawn_blocking(move || list(&state, &payload))
        .await
        .map_err(|error| RpcError::new(error.to_string()))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_library_has_attachments_and_linked_results_that_still_exist() {
        let (state, root) = crate::rpc::features::tests::test_state();
        let work = root.join("work");
        std::fs::create_dir_all(work.join("out")).unwrap();
        std::fs::create_dir_all(&state.config.attachments_dir).unwrap();
        for name in ["out/a report (1).pdf", "chart.png", "main.rs", "sheet.xlsx"] {
            std::fs::write(work.join(name), b"1234").unwrap();
        }
        std::fs::write(state.config.attachments_dir.join("shot-1.png"), b"png").unwrap();
        let at = crate::rpc::orchestration::now_iso();
        let say = |id: &str, role: &str, text: &str, files: Value, source: &str| {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.upsert_thread_message_full(
                "t1", id, None, role, text, false, Some(&files.to_string()), None, None, source,
                None, None, &at, &at,
            )
            .unwrap();
        };
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.upsert_thread(
                "t1", "p-1", "Quarterly numbers", "{}", "full-access", "default", None,
                work.to_str(), "local", &at, &at,
            )
            .unwrap();
        }
        let attached = |id: &str| {
            json!([{ "type": "image", "id": id, "name": "Shot.png", "mimeType": "image/png" }])
        };
        say("m1", "user", "see `chart.png`", attached("shot-1"), "native");
        say("m2", "user", "gone", attached("shot-2"), "native");
        let pdf = work.join("out/a report (1).pdf");
        let pdf = pdf.to_str().unwrap().replace('\\', "/").replace(' ', "%20");
        let reply = format!(
            "[Report](<{}>) ![c](chart.png) again [c](./chart.png \"t\") `sheet.xlsx` \
             [code](main.rs) [web](https://x.test/a.png) [no](missing.pdf)",
            if pdf.starts_with('/') { format!("file://{pdf}") } else { format!("file:///{pdf}") },
        );
        say("m3", "assistant", &reply, json!([]), "native");
        say("m4", "assistant", "![c](chart.png)", json!([]), "fork-import");

        let ask = |payload: Value| {
            let state = state.clone();
            async move { handle(&state, "library.list", payload).await.unwrap() }
        };
        let names = |page: &Value| -> Vec<String> {
            let items = page["items"].as_array().unwrap().iter();
            items.map(|item| item["name"].as_str().unwrap().to_string()).collect()
        };
        let all = ask(json!({})).await;
        assert_eq!(names(&all), ["a report (1).pdf", "chart.png", "sheet.xlsx", "Shot.png"]);
        assert_eq!(all["nextCursor"], Value::Null);
        assert_eq!(all["items"][1]["messageId"], "m3");
        assert_eq!(all["items"][3]["attachmentId"], "shot-1");
        assert_eq!(all["items"][3]["origin"], "user");
        assert_eq!(names(&ask(json!({ "kind": "pdf" })).await), ["a report (1).pdf"]);
        assert_eq!(names(&ask(json!({ "search": "SHOT" })).await), ["Shot.png"]);
        assert_eq!(names(&ask(json!({ "search": "quarterly" })).await).len(), 4);

        let first = ask(json!({ "limit": 1 })).await;
        let rest = ask(json!({ "limit": 1, "cursor": first["nextCursor"] })).await;
        assert_eq!(names(&rest), ["Shot.png"]);
        let error = handle(&state, "library.drop", json!({})).await.unwrap_err();
        assert_eq!(error.code.as_deref(), Some("METHOD_NOT_FOUND"));
        let _ = std::fs::remove_dir_all(root);
    }
}
