//! Claude models published in `catalog/models.json` on `main`, so a new release can be picked
//! before an app release or a CLI update lists it. The document can only add model ids and names:
//! what the runtime reports wins, and capabilities come from the newest known model of the family.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::AppState;

const URL: &str =
    "https://raw.githubusercontent.com/Locotine/saint-hyper-agent/main/catalog/models.json";
const REFRESH_AFTER: Duration = Duration::from_secs(6 * 60 * 60);
const RETRY_AFTER: Duration = Duration::from_secs(15 * 60);
/// Several accounts refresh at once; one download serves them all.
const FORCED_AGAIN_AFTER: Duration = Duration::from_secs(30);
const DOWNLOAD_LIMIT: Duration = Duration::from_secs(5);
const MAX_BYTES: usize = 256 * 1024;
const MAX_MODELS: usize = 50;

#[derive(Clone, Debug, PartialEq)]
struct Model {
    slug: String,
    name: String,
}

#[derive(Default)]
struct Known {
    models: Vec<Model>,
    /// The copy on disk was read.
    loaded: bool,
    downloaded: Option<Instant>,
    attempted: Option<Instant>,
}

pub struct ClaudeModelCatalog {
    url: Option<String>,
    known: Mutex<Known>,
    /// Held during a download, so there is only one.
    downloading: Arc<Mutex<()>>,
}

impl Default for ClaudeModelCatalog {
    fn default() -> Self {
        // Tests never reach the network.
        Self::at((!cfg!(test)).then(|| URL.to_string()))
    }
}

impl ClaudeModelCatalog {
    fn at(url: Option<String>) -> Self {
        Self {
            url,
            known: Mutex::default(),
            downloading: Arc::default(),
        }
    }
}

/// `None` for a document that must not replace the current one.
fn parse(document: &Value) -> Option<Vec<Model>> {
    if document["version"] != 1 {
        return None;
    }
    let entries = document["claudeAgent"].as_array()?;
    if entries.len() > MAX_MODELS {
        return None;
    }
    entries
        .iter()
        .map(|entry| {
            let slug = entry["slug"].as_str().filter(|slug| is_model_id(slug))?;
            let name = entry["name"].as_str().map(str::trim)?;
            (!name.is_empty() && name.chars().count() <= 64).then(|| Model {
                slug: slug.into(),
                name: name.into(),
            })
        })
        .collect()
}

/// `claude-<family>-<major>[-<minor>]`.
fn is_model_id(slug: &str) -> bool {
    let Some(rest) = slug.strip_prefix("claude-") else {
        return false;
    };
    let mut parts = rest.split('-');
    let family = parts.next().unwrap_or_default();
    let numbers: Vec<&str> = parts.collect();
    !family.is_empty()
        && family.bytes().all(|b| b.is_ascii_lowercase())
        && matches!(numbers.len(), 1 | 2)
        && numbers
            .iter()
            .all(|n| matches!(n.len(), 1 | 2) && n.bytes().all(|b| b.is_ascii_digit()))
}

fn stored_at(state: &AppState) -> PathBuf {
    state.config.state_dir.join("claude-model-catalog.json")
}

async fn read_stored(path: &Path) -> Vec<Model> {
    let stored = tokio::fs::read(path).await.unwrap_or_default();
    serde_json::from_slice(&stored)
        .ok()
        .and_then(|document| parse(&document))
        .unwrap_or_default()
}

async fn download(client: &reqwest::Client, url: &str) -> Result<Value, String> {
    let mut response = client
        .get(url)
        .timeout(DOWNLOAD_LIMIT)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| error.to_string())?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_BYTES {
            return Err("the document is too large".into());
        }
    }
    serde_json::from_slice(&body).map_err(|error| error.to_string())
}

/// Downloads the document when it is due. A failure keeps the last valid copy.
async fn update(state: &AppState, forced: bool) {
    let catalog = &state.claude_model_catalog;
    let Some(url) = &catalog.url else {
        return;
    };
    let _downloading = catalog.downloading.lock().await;
    {
        let mut known = catalog.known.lock().await;
        let within = |at: Option<Instant>, limit| at.is_some_and(|at| at.elapsed() < limit);
        let recent = if forced {
            within(known.attempted, FORCED_AGAIN_AFTER)
        } else {
            within(known.downloaded, REFRESH_AFTER) || within(known.attempted, RETRY_AFTER)
        };
        if recent {
            return;
        }
        known.attempted = Some(Instant::now());
    }
    let document = match download(&state.http_client, url).await {
        Ok(document) => document,
        Err(error) => {
            tracing::debug!(%error, "could not download the Claude model catalog");
            return;
        }
    };
    let Some(models) = parse(&document) else {
        tracing::warn!("ignored an invalid Claude model catalog");
        return;
    };
    {
        let mut known = catalog.known.lock().await;
        known.models = models;
        known.loaded = true;
        known.downloaded = Some(Instant::now());
    }
    let contents = document.to_string();
    if let Err(error) =
        crate::keybindings::write_file_atomically(&stored_at(state), contents.as_bytes())
    {
        tracing::warn!(%error, "could not store the Claude model catalog");
    }
}

async fn models(state: &Arc<AppState>, refresh: bool) -> Vec<Model> {
    if refresh {
        update(state, true).await;
    } else {
        let state = state.clone();
        tokio::spawn(async move { update(&state, false).await });
    }
    let mut known = state.claude_model_catalog.known.lock().await;
    if !known.loaded {
        known.models = read_stored(&stored_at(state)).await;
        known.loaded = true;
    }
    known.models.clone()
}

/// `listed` (rows of `provider.listModels`) with the published models Claude did not report.
pub(crate) async fn with_published(
    state: &Arc<AppState>,
    mut listed: Vec<Value>,
    refresh: bool,
) -> Vec<Value> {
    // `claude-opus-5-6[1m]` is the same model with another window.
    let id = |value: &Value| {
        let id = value.as_str().unwrap_or_default();
        id.split('[').next().unwrap_or_default().to_string()
    };
    let reported: std::collections::HashSet<String> = listed
        .iter()
        .flat_map(|row| [id(&row["slug"]), id(&row["resolvedModel"])])
        .collect();
    let missing: Vec<Value> = models(state, refresh)
        .await
        .into_iter()
        .filter(|model| !reported.contains(&model.slug))
        .map(|model| json!({ "value": model.slug, "displayName": model.name }))
        .collect();
    listed.extend(saint_providers::claude_discovery::map_claude_models(
        &missing,
    ));
    listed
}

/// Keeps the document current from startup on, so the first model list already has it.
pub(crate) fn spawn_updates(state: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            update(&state, false).await;
            tokio::time::sleep(REFRESH_AFTER).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_claude_entries_are_accepted() {
        let published = include_str!("../../../catalog/models.json");
        assert!(parse(&serde_json::from_str(published).unwrap()).is_some());
        let one = |version: i64, slug: &str, name: &str| {
            parse(&json!({ "version": version, "claudeAgent": [{ "slug": slug, "name": name }] }))
        };
        assert!(one(1, "claude-opus-6", "Claude Opus 6").is_some());
        assert!(one(2, "claude-opus-6", "Claude Opus 6").is_none());
        for slug in [
            "gpt-6",
            "opus",
            "claude-opus",
            "claude-opus-5-6[1m]",
            "claude-opus-5-6-7",
        ] {
            assert!(one(1, slug, "Name").is_none(), "{slug}");
        }
        assert!(one(1, "claude-opus-6", " ").is_none());
        let entry = json!({ "slug": "claude-opus-6", "name": "Claude Opus 6" });
        let many = vec![entry; MAX_MODELS + 1];
        assert!(parse(&json!({ "version": 1, "claudeAgent": many })).is_none());
    }

    #[tokio::test]
    async fn published_models_fill_gaps_and_survive_a_failed_download() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let answers = [
            r#"{"version":1,"claudeAgent":[{"slug":"claude-opus-5-6","name":"Claude Opus 5.6"},{"slug":"claude-sonnet-5-6","name":"Claude Sonnet 5.6"}]}"#,
            r#"{"version":9}"#,
        ];
        tokio::spawn(async move {
            for body in answers {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 2048];
                let _ = stream.read(&mut request).await;
                let head = "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length:";
                let answer = format!("{head} {}\r\n\r\n{body}", body.len());
                stream.write_all(answer.as_bytes()).await.unwrap();
            }
        });
        let (mut state, tmp) = crate::rpc::server_and_provider::tests::isolated_state();
        let url = format!("http://{address}/models.json");
        let reset = |state: &mut Arc<AppState>, url: Option<String>| {
            let mut fresh = (**state).clone();
            fresh.claude_model_catalog = Arc::new(ClaudeModelCatalog::at(url));
            *state = Arc::new(fresh);
        };
        reset(&mut state, Some(url));
        let listed = vec![
            json!({ "slug": "opus[1m]", "resolvedModel": "claude-opus-5-6[1m]", "name": "Opus" }),
        ];
        let slugs = |rows: Vec<Value>| -> Vec<String> {
            let slugs = rows
                .iter()
                .map(|row| row["slug"].as_str().unwrap().to_string());
            slugs.collect()
        };
        let rows = with_published(&state, listed.clone(), true).await;
        // The new model has the effort levels of its family.
        assert!(rows[1]["optionDescriptors"].is_array());
        let both = ["opus[1m]", "claude-sonnet-5-6"];
        assert_eq!(slugs(rows), both);

        // An invalid document, then no network after a restart.
        state.claude_model_catalog.known.lock().await.attempted = None;
        assert_eq!(
            slugs(with_published(&state, listed.clone(), true).await),
            both
        );
        reset(&mut state, None);
        assert_eq!(slugs(with_published(&state, listed, false).await), both);
        let _ = std::fs::remove_dir_all(tmp);
    }
}
