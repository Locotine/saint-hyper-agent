//! The `saint_show_visual` tool (TypeScript `agentGateway/inlineVisualTools.ts`): an agent
//! publishes a visual into its own running turn, shown inline in its reply. Usually a
//! component spec the app draws natively; a self-contained HTML document otherwise.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use sha2::Digest as _;

use super::inline_visual_spec::{check_formula, decode_blocks, Js, INLINE_VISUAL_BLOCK_TYPES};
use super::tool_input::read_number;
use super::{load_tools, GatewayCaller, GatewayTool, ToolFailure, ToolGroup};
use crate::AppState;

type ToolResult = Result<Value, ToolFailure>;

/// A turn that keeps publishing visuals is almost certainly looping; refuse past this.
const INLINE_VISUALS_PER_TURN_LIMIT: usize = 6;
const TRACKED_TURNS_MAX: usize = 512;
const MAX_SPEC_BYTES: usize = 64 * 1024;
const MAX_HTML_BYTES: usize = 256 * 1024;
const MAX_TITLE_LENGTH: usize = 120;
const MIN_HEIGHT: f64 = 80.0;
const MAX_HEIGHT: f64 = 1600.0;
const DEFAULT_HEIGHT: f64 = 320.0;
const EMBED_FENCE: &str = "saint-visual";
const ACTIVITY_KIND: &str = "visual.shown";

/// Held from creation through the activity append and rollback, so overlapping retries never
/// delete a document a successful publication references.
static PUBLICATION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Visual ids published per running turn, oldest turn first. In memory only: a restart resets
/// the count, which is fine for a guard against a looping agent.
#[derive(Default)]
struct PublishedVisuals {
    order: VecDeque<String>,
    by_turn: HashMap<String, HashSet<String>>,
}

fn published() -> &'static Mutex<PublishedVisuals> {
    static PUBLISHED: std::sync::OnceLock<Mutex<PublishedVisuals>> = std::sync::OnceLock::new();
    PUBLISHED.get_or_init(Default::default)
}

pub(super) fn tools() -> Vec<GatewayTool> {
    load_tools(
        include_str!("inline_visual_tools.json"),
        ToolGroup::InlineVisual,
    )
}

pub(super) async fn call(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    name: &str,
    args: &Value,
) -> ToolResult {
    match name {
        "saint_show_visual" => {
            let _guard = PUBLICATION_LOCK.lock().await;
            show_visual(state, caller, args).await
        }
        other => Err(format!("Unknown Saint tool \"{other}\".").into()),
    }
}

struct Draft {
    title: String,
    format: &'static str,
    /// What is stored: the normalized spec JSON, or the HTML document.
    source: String,
    height: f64,
    byte_length: usize,
}

/// JavaScript `Math.round`.
fn js_round(n: f64) -> f64 {
    (n + 0.5).floor()
}

fn clamp_height(height: Option<f64>) -> f64 {
    js_round(height.unwrap_or(DEFAULT_HEIGHT)).clamp(MIN_HEIGHT, MAX_HEIGHT)
}

/// The title as the transcript label shows it: control characters and runs of spacing
/// become one space.
fn clean_title(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_space = false;
    for c in raw.chars() {
        if c.is_control() || c.is_whitespace() || c == '\u{feff}' {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(c);
            in_space = false;
        }
    }
    out.trim_matches(' ').to_string()
}

fn read_draft(args: &Value) -> Result<Draft, ToolFailure> {
    let Some(raw_title) = args.get("title").and_then(Value::as_str) else {
        return Err("Argument \"title\" must be a non-empty string.".into());
    };
    let title = clean_title(raw_title);
    if title.is_empty() {
        return Err("Argument \"title\" must be a non-empty string.".into());
    }
    if title.encode_utf16().count() > MAX_TITLE_LENGTH {
        return Err(
            format!("Argument \"title\" must be at most {MAX_TITLE_LENGTH} characters.").into(),
        );
    }
    let blocks = args.get("blocks").filter(|v| !v.is_null());
    let html = args.get("html").filter(|v| !v.is_null());
    if blocks.is_some() == html.is_some() {
        return Err("Send exactly one of \"blocks\" or \"html\".".into());
    }
    if let Some(raw) = blocks {
        let blocks = read_spec_blocks(raw)?;
        let mut source = String::from("{\"blocks\":");
        Js::Arr(blocks).stringify(&mut source);
        source.push('}');
        let byte_length = source.len();
        if byte_length > MAX_SPEC_BYTES {
            return Err(format!(
                "The blocks are {} KiB; the limit is {} KiB. Show fewer rows or points.",
                byte_length.div_ceil(1024),
                MAX_SPEC_BYTES / 1024
            )
            .into());
        }
        let spec: Value = serde_json::from_str(&source).unwrap_or(Value::Null);
        let height = estimate_spec_height(spec["blocks"].as_array().map_or(&[], Vec::as_slice));
        return Ok(Draft {
            title,
            format: "components",
            source,
            height,
            byte_length,
        });
    }
    let html = html
        .and_then(Value::as_str)
        .filter(|h| !h.trim().is_empty())
        .ok_or_else(|| ToolFailure::from("Argument \"html\" must be a non-empty HTML document."))?;
    let byte_length = html.len();
    if byte_length > MAX_HTML_BYTES {
        return Err(format!(
            "The page is {} KiB; the limit is {} KiB. Remove embedded data or simplify the page.",
            byte_length.div_ceil(1024),
            MAX_HTML_BYTES / 1024
        )
        .into());
    }
    let requested = read_number(args, "height")?;
    Ok(Draft {
        title,
        format: "html",
        source: html.to_string(),
        height: clamp_height(requested),
        byte_length,
    })
}

/// The schema checks shapes; this adds the rules that span fields, so a spec that passes
/// always renders as the agent meant.
fn read_spec_blocks(raw: &Value) -> Result<Vec<Js>, ToolFailure> {
    let blocks = decode_blocks(raw).map_err(|message| {
        ToolFailure::from(format!(
            "Invalid blocks: {message}\nBlock types: {}.",
            INLINE_VISUAL_BLOCK_TYPES.join(", ")
        ))
    })?;
    let mut source = String::new();
    Js::Arr(blocks.clone()).stringify(&mut source);
    let decoded: Value = serde_json::from_str(&source).unwrap_or(Value::Null);
    for (index, block) in decoded.as_array().into_iter().flatten().enumerate() {
        check_block(block, &format!("blocks[{index}]"))?;
    }
    Ok(blocks)
}

fn check_block(block: &Value, path: &str) -> Result<(), ToolFailure> {
    let fail = |message: String| -> Result<(), ToolFailure> {
        Err(format!("Invalid blocks: {message}\n  at {path}").into())
    };
    let len = |v: &Value| v.as_array().map_or(0, Vec::len);
    match block["type"].as_str().unwrap_or_default() {
        "line-chart" => {
            let labels = len(&block["labels"]);
            for (index, series) in block["series"].as_array().into_iter().flatten().enumerate() {
                let values = len(&series["values"]);
                if values != labels {
                    return fail(format!(
                        "series {index} \"{}\" has {values} values for {labels} labels",
                        series["name"].as_str().unwrap_or_default()
                    ));
                }
            }
        }
        "table" => {
            let columns = len(&block["columns"]);
            let rows = block["rows"].as_array().map_or(&[][..], Vec::as_slice);
            for (index, row) in rows.iter().enumerate() {
                if len(row) != columns {
                    return fail(format!(
                        "row {index} has {} cells for {columns} columns",
                        len(row)
                    ));
                }
            }
            if let Some(highlight) = block["highlightRow"].as_f64() {
                if highlight >= rows.len() as f64 {
                    return fail(format!(
                        "highlightRow {} is past the last row",
                        super::inline_visual_spec::js_number(highlight)
                    ));
                }
            }
        }
        "calculator" => {
            let mut ids = HashSet::new();
            for input in block["inputs"].as_array().into_iter().flatten() {
                let id = input["id"].as_str().unwrap_or_default().to_string();
                if ids.contains(&id) {
                    return fail(format!("id \"{id}\" is used twice"));
                }
                ids.insert(id.clone());
                if let (Some(min), Some(max)) = (input["min"].as_f64(), input["max"].as_f64()) {
                    if min > max {
                        return fail(format!("input \"{id}\" has min above max"));
                    }
                }
            }
            // Outputs read inputs and the outputs above them, in order.
            for output in block["outputs"].as_array().into_iter().flatten() {
                let formula = output["formula"].as_str().unwrap_or_default();
                if let Err(error) = check_formula(formula, &ids) {
                    return fail(format!(
                        "formula of \"{}\": {error}",
                        output["label"].as_str().unwrap_or_default()
                    ));
                }
                if let Some(id) = output["id"].as_str() {
                    if ids.contains(id) {
                        return fail(format!("id \"{id}\" is used twice"));
                    }
                    ids.insert(id.to_string());
                }
            }
        }
        "tabs" => {
            for (tab_index, tab) in block["tabs"].as_array().into_iter().flatten().enumerate() {
                for (index, child) in tab["blocks"].as_array().into_iter().flatten().enumerate() {
                    check_block(child, &format!("{path}.tabs[{tab_index}].blocks[{index}]"))?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Space held while the spec loads, so the transcript grows once rather than jumping.
fn estimate_spec_height(blocks: &[Value]) -> f64 {
    const GAP: f64 = 16.0;
    fn estimate(block: &Value) -> f64 {
        let titled = if block.get("title").is_some() {
            28.0
        } else {
            0.0
        };
        let len = |v: &Value| v.as_array().map_or(0, Vec::len) as f64;
        let items = block["items"].as_array().map_or(&[][..], Vec::as_slice);
        match block["type"].as_str().unwrap_or_default() {
            "markdown" => {
                let units = block["text"]
                    .as_str()
                    .map_or(0, |t| t.encode_utf16().count());
                24.0 * (units as f64 / 90.0).ceil().max(1.0)
            }
            "stats" => 88.0,
            "bar-chart" => {
                let per = if items.iter().any(|i| i.get("baseline").is_some()) {
                    40.0
                } else {
                    28.0
                };
                titled + items.len() as f64 * per
            }
            "line-chart" => titled + 220.0,
            "table" => titled + 36.0 + len(&block["rows"]).min(12.0) * 34.0,
            "list" => {
                let detailed = items
                    .iter()
                    .any(|i| i["detail"].as_str().is_some_and(|d| !d.is_empty()));
                titled + items.len() as f64 * if detailed { 48.0 } else { 30.0 }
            }
            "callout" => 64.0,
            "compare" => {
                let most = block["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|o| len(&o["points"]))
                    .fold(f64::NEG_INFINITY, f64::max);
                72.0 + most * 28.0
            }
            "calculator" => {
                titled + 32.0 + len(&block["inputs"]) * 52.0 + len(&block["outputs"]) * 32.0
            }
            "choices" => {
                let prompt = if block["prompt"].as_str().is_some_and(|p| !p.is_empty()) {
                    28.0
                } else {
                    0.0
                };
                prompt + len(&block["options"]) * 36.0
            }
            "tabs" => {
                44.0 + block["tabs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|tab| {
                        tab["blocks"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .fold(-GAP, |sum, child| sum + estimate(child) + GAP)
                    })
                    .fold(f64::NEG_INFINITY, f64::max)
            }
            _ => 0.0,
        }
    }
    clamp_height(Some(
        blocks
            .iter()
            .fold(-GAP, |sum, block| sum + estimate(block) + GAP),
    ))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// TypeScript `stableGatewayDigest` of `{ kind, threadId, turnId, sha256, title, height }`:
/// keys sorted, values as `JSON.stringify` writes them.
fn visual_digest(thread_id: &str, turn_id: &str, sha256: &str, title: &str, height: f64) -> String {
    let canonical = format!(
        "{{\"height\":{},\"kind\":\"inline-visual\",\"sha256\":{},\"threadId\":{},\"title\":{},\"turnId\":{}}}",
        super::inline_visual_spec::js_number(height),
        Value::from(sha256),
        Value::from(thread_id),
        Value::from(title),
        Value::from(turn_id),
    );
    hex(&sha2::Sha256::digest(canonical))[..32].to_string()
}

/// TypeScript `toSafeThreadAttachmentSegment` is not empty: the thread id has a character an
/// attachment path can carry.
fn thread_has_attachment_segment(thread_id: &str) -> bool {
    thread_id.trim().chars().any(|c| c.is_ascii_alphanumeric())
}

/// TypeScript `writeInlineVisual`: writes the document through a temporary file, so a reader
/// never sees half a page. Returns the path and whether the file already existed.
fn write_visual(
    state: &AppState,
    thread_id: &str,
    visual_id: &str,
    html: &str,
) -> Result<(std::path::PathBuf, bool), String> {
    if !thread_has_attachment_segment(thread_id) {
        return Err("The visual could not be stored for this thread.".into());
    }
    let directory = state
        .config
        .attachments_dir
        .join("visuals")
        .join(hex(&sha2::Sha256::digest(thread_id.as_bytes())));
    let file_path = directory.join(format!("{visual_id}.html"));
    let existed = file_path.is_file();
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&directory).map_err(|e| e.to_string())?;
    let temporary = directory.join(format!("{visual_id}.html.{}.tmp", uuid::Uuid::new_v4()));
    let written = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        std::io::Write::write_all(&mut options.open(&temporary)?, html.as_bytes())?;
        std::fs::rename(&temporary, &file_path)
    })();
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(error.to_string());
    }
    Ok((file_path, existed))
}

async fn show_visual(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let draft = read_draft(args)?;
    let Some(turn_id) = caller.turn_id.clone() else {
        return Err("Visuals can only be shown during an active turn.".into());
    };
    let sha256 = hex(&sha2::Sha256::digest(draft.source.as_bytes()));
    let digest = visual_digest(
        &caller.thread_id,
        &turn_id,
        &sha256,
        &draft.title,
        draft.height,
    );
    let visual_id = format!("vis_{digest}");
    let turn_key = format!("{}\u{0}{turn_id}", caller.thread_id);
    {
        let published = published()
            .lock()
            .map_err(|_| "The visual could not be shown.")?;
        let count = published.by_turn.get(&turn_key).map_or(0, HashSet::len);
        let known = published
            .by_turn
            .get(&turn_key)
            .is_some_and(|ids| ids.contains(&visual_id));
        if !known && count >= INLINE_VISUALS_PER_TURN_LIMIT {
            return Err(format!(
                "This turn already shows {INLINE_VISUALS_PER_TURN_LIMIT} visuals. Combine them into one visual instead."
            )
            .into());
        }
    }

    let (file_path, existed) = write_visual(state, &caller.thread_id, &visual_id, &draft.source)
        .map_err(|e| format!("The visual could not be saved: {e}"))?;
    // Only a file this call created is removed on failure: an identical retry shares the id,
    // and its earlier success must keep its page.
    let discard_new_file = || {
        if !existed {
            let _ = std::fs::remove_file(&file_path);
        }
    };

    // Stop may have ended the turn while the page was written; a stopped turn must not gain
    // a row.
    if let Err(error) = super::assert_caller_turn_active(state, caller) {
        discard_new_file();
        return Err(error.message.into());
    }
    let created_at = crate::rpc::features::now_iso();
    let appended = crate::rpc::orchestration::dispatch_command(
        state.clone(),
        json!({
            "type": "thread.activity.append",
            "commandId": format!("agent:{digest}:inline-visual"),
            "threadId": caller.thread_id,
            "activity": {
                "id": format!("gateway:{digest}:inline-visual"),
                "tone": "info",
                "kind": ACTIVITY_KIND,
                "summary": format!("Visual: {}", draft.title),
                "payload": {
                    "visualId": visual_id,
                    "format": draft.format,
                    "title": draft.title,
                    "height": draft.height,
                    "byteLength": draft.byte_length,
                    "sha256": sha256,
                },
                "turnId": turn_id,
                "createdAt": created_at,
            },
            "createdAt": created_at,
        }),
    )
    .await;
    if let Err(error) = appended {
        discard_new_file();
        return Err(format!("The visual could not be shown: {}", error.message).into());
    }
    {
        let mut published = published()
            .lock()
            .map_err(|_| "The visual could not be shown.")?;
        if !published.by_turn.contains_key(&turn_key) {
            while published.order.len() >= TRACKED_TURNS_MAX {
                if let Some(oldest) = published.order.pop_front() {
                    published.by_turn.remove(&oldest);
                }
            }
            published.order.push_back(turn_key.clone());
        }
        published
            .by_turn
            .entry(turn_key)
            .or_default()
            .insert(visual_id.clone());
    }
    let embed = format!("```{EMBED_FENCE}\n{visual_id}\n```");
    Ok(json!({
        "visualId": visual_id,
        "title": draft.title,
        "embed": embed,
        "message": format!(
            "Place the visual in your reply by writing this block on its own lines where it belongs:\n{embed}\nState the key finding in words around it; do not describe the visual or say where it is."
        ),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(result: Result<Draft, ToolFailure>) -> String {
        match result {
            Err(ToolFailure::Text(text)) => text,
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("expected a failure"),
        }
    }

    #[test]
    fn drafts_are_checked_like_typescript() {
        assert_eq!(
            text(read_draft(
                &json!({ "title": " \u{7}\t ", "html": "<p>x</p>" })
            )),
            "Argument \"title\" must be a non-empty string."
        );
        assert_eq!(
            text(read_draft(
                &json!({ "title": "x".repeat(121), "html": "<p/>" })
            )),
            "Argument \"title\" must be at most 120 characters."
        );
        assert_eq!(
            text(read_draft(&json!({ "title": "T" }))),
            "Send exactly one of \"blocks\" or \"html\"."
        );
        assert_eq!(
            text(read_draft(&json!({ "title": "T", "html": "  " }))),
            "Argument \"html\" must be a non-empty HTML document."
        );
        assert_eq!(
            text(read_draft(
                &json!({ "title": "T", "blocks": [{ "type": "line-chart", "labels": ["a", "b"], "series": [{ "name": " S ", "values": [1, 2, 3] }] }] })
            )),
            "Invalid blocks: series 0 \"S\" has 3 values for 2 labels\n  at blocks[0]"
        );
        assert_eq!(
            text(read_draft(&json!({ "title": "T", "blocks": [{ "type": "tabs", "tabs": [
                { "label": "a", "blocks": [{ "type": "markdown", "text": "x" }] },
                { "label": "b", "blocks": [{ "type": "calculator", "inputs": [{ "id": "a", "label": "A", "value": 1 }], "outputs": [{ "label": "Out", "formula": "a + b" }] }] },
            ] }] }))),
            "Invalid blocks: formula of \"Out\": unknown input \"b\"\n  at blocks[0].tabs[1].blocks[0]"
        );
        assert!(text(read_draft(&json!({ "title": "T", "blocks": [] })))
            .starts_with("Invalid blocks: Expected a value with a length of at least 1, got []\n  at [\"blocks\"]\nBlock types: markdown, stats,"));

        let draft = read_draft(&json!({ "title": "  Q1\n\nsales ", "blocks": [
            { "type": "stats", "items": [{ "label": "Revenue", "value": "$4M" }] },
            { "type": "table", "title": "By region", "columns": [{ "label": "R" }], "rows": [["EU"], ["US"]] },
        ] }))
        .unwrap();
        assert_eq!(draft.title, "Q1 sales");
        assert_eq!(draft.format, "components");
        assert_eq!(
            draft.source,
            r#"{"blocks":[{"type":"stats","items":[{"label":"Revenue","value":"$4M"}]},{"type":"table","title":"By region","columns":[{"label":"R"}],"rows":[["EU"],["US"]]}]}"#
        );
        // 88 + 16 + (28 + 36 + 2 * 34)
        assert_eq!(draft.height, 236.0);
        let page = read_draft(&json!({ "title": "T", "html": "<p>x</p>", "height": 2.5 })).unwrap();
        assert_eq!((page.format, page.height), ("html", 80.0));
        assert_eq!(
            read_draft(&json!({ "title": "T", "html": "<p/>" }))
                .unwrap()
                .height,
            320.0
        );
    }

    #[test]
    fn the_digest_matches_typescript() {
        // TypeScript: stableGatewayDigest({ kind: "inline-visual", threadId: "t-1",
        // turnId: "turn-1", sha256: "ab", title: "T", height: 320 }).
        assert_eq!(
            visual_digest("t-1", "turn-1", "ab", "T", 320.0),
            hex(&sha2::Sha256::digest(
                r#"{"height":320,"kind":"inline-visual","sha256":"ab","threadId":"t-1","title":"T","turnId":"turn-1"}"#
            ))[..32]
        );
    }

    #[tokio::test]
    async fn a_visual_is_stored_shown_once_and_capped_per_turn() {
        use super::super::flow_tools::tests::{body_of, call_as, running, text_of};
        let (state, tmp) = crate::rpc::features::tests::test_state();
        running(&state, "t-v", "t-v:turn");
        let args = json!({ "title": "Chart", "blocks": [{ "type": "markdown", "text": "hi" }] });
        let shown = body_of(&call_as(&state, "t-v", "saint_show_visual", args.clone()).await);
        let visual_id = shown["visualId"].as_str().unwrap().to_string();
        assert!(visual_id.starts_with("vis_") && visual_id.len() == 36);
        assert_eq!(shown["embed"], format!("```saint-visual\n{visual_id}\n```"));
        let stored = state
            .config
            .attachments_dir
            .join("visuals")
            .join(hex(&sha2::Sha256::digest(b"t-v")))
            .join(format!("{visual_id}.html"));
        assert_eq!(
            std::fs::read_to_string(&stored).unwrap(),
            r#"{"blocks":[{"type":"markdown","text":"hi"}]}"#
        );
        // A retry is the same visual and the same row.
        let again = body_of(&call_as(&state, "t-v", "saint_show_visual", args).await);
        assert_eq!(again["visualId"], visual_id.as_str());
        let activities = state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .get_thread_json("t-v")
            .unwrap()
            .unwrap()["activities"]
            .clone();
        let rows: Vec<&Value> = activities
            .as_array()
            .unwrap()
            .iter()
            .filter(|a| a["kind"] == "visual.shown")
            .collect();
        assert_eq!(rows.len(), 1, "{activities}");
        assert_eq!(rows[0]["summary"], "Visual: Chart");
        assert_eq!(rows[0]["payload"]["format"], "components");
        assert_eq!(rows[0]["turnId"], "t-v:turn");
        for n in 0..5 {
            let other = json!({ "title": format!("V{n}"), "html": "<p>x</p>" });
            body_of(&call_as(&state, "t-v", "saint_show_visual", other).await);
        }
        let seventh = call_as(
            &state,
            "t-v",
            "saint_show_visual",
            json!({ "title": "V7", "html": "<p>x</p>" }),
        )
        .await;
        assert_eq!(
            text_of(&seventh),
            "This turn already shows 6 visuals. Combine them into one visual instead."
        );
        // Deleting the thread removes its visuals.
        crate::rpc::orchestration::dispatch_command(
            state.clone(),
            json!({ "type": "thread.delete", "commandId": "c-del", "threadId": "t-v" }),
        )
        .await
        .unwrap();
        assert!(!stored.parent().unwrap().exists());
        let _ = std::fs::remove_dir_all(tmp);
    }
}
