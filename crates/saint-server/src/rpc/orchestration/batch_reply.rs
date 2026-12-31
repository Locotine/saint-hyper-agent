//! Lets Claude finish with the work itself: a `saint_batch` that changes and checks files can
//! bring the final answer as `reply`. When everything in it succeeded there is nothing left to
//! decide, so Saint shows the answer and ends the turn, instead of sending the whole conversation
//! to the model once more only to hear that it is done.

use serde_json::{json, Value};

pub(super) const HOOK: &str = "saint-batch-reply";
const BATCH: &str = "mcp__saint__saint_batch";

pub(super) fn registration() -> Value {
    json!({ "matcher": BATCH, "hookCallbackIds": [HOOK] })
}

/// The tools the model called in its latest response, and the reply that ended the turn.
#[derive(Default)]
pub(super) struct BatchReply {
    response: String,
    calls: usize,
    reply: Option<String>,
}

impl BatchReply {
    /// Counts the calls of each response: the model has not seen what the others returned.
    pub fn on_line(&mut self, line: &Value) {
        if line["type"] != "assistant" || !line["parent_tool_use_id"].is_null() {
            return;
        }
        let id = line["message"]["id"].as_str().unwrap_or_default();
        if self.response != id {
            self.response = id.to_string();
            self.calls = 0;
        }
        let blocks = line["message"]["content"].as_array();
        let calls = |block: &&Value| block["type"] == "tool_use";
        self.calls += blocks.into_iter().flatten().filter(calls).count();
    }

    pub fn respond(&mut self, request: &Value) -> Value {
        let hook = &request["input"];
        let reply = hook["tool_input"]["reply"].as_str().unwrap_or_default().trim();
        let finished = !reply.is_empty()
            && hook["agent_id"].is_null()
            && self.calls <= 1
            && body(&hook["tool_response"]).is_some_and(|body| settles(&hook["tool_input"], &body));
        if !finished {
            return json!({});
        }
        self.reply = Some(reply.to_string());
        json!({ "continue": false, "stopReason": "Saint showed the reply of the batch." })
    }

    /// The lines to read in place of the result of a turn that ended this way: the answer as
    /// Claude would have streamed it, then the result.
    pub fn answer(&mut self, result: &Value) -> Option<[String; 3]> {
        if result["terminal_reason"] != "hook_stopped" {
            return None;
        }
        let reply = self.reply.take()?;
        let event = |event: Value| json!({ "type": "stream_event", "event": event }).to_string();
        let mut result = result.clone();
        result["terminal_reason"] = json!("completed");
        result["result"] = json!(reply);
        Some([
            event(json!({ "type": "content_block_start", "content_block": { "type": "text", "text": "" } })),
            event(json!({ "type": "content_block_delta", "delta": { "type": "text_delta", "text": reply } })),
            result.to_string(),
        ])
    }
}

/// What the tool returned, however Claude Code hands it to a hook.
fn body(response: &Value) -> Option<Value> {
    match response {
        Value::String(text) => serde_json::from_str(text).ok(),
        Value::Array(parts) => parts.iter().find_map(|part| body(&part["text"])),
        Value::Object(fields) if fields.contains_key("content") => body(&response["content"]),
        Value::Object(_) => Some(response.clone()),
        _ => None,
    }
}

/// Files that no test or type check reads: their syntax was checked when they were written.
const DATA_FILES: &[&str] = &["md", "txt", "json", "jsonc", "toml", "yaml", "yml"];

/// Whether the batch proved what it changed and left nothing for the model to look at.
fn settles(input: &Value, batch: &Value) -> bool {
    let results = batch["results"].as_array().map(Vec::as_slice).unwrap_or_default();
    let asked = input["calls"].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut checks = asked.iter().filter(|call| call["tool"] == "saint_run_check").map(|call| &call["arguments"]);
    // Edits that no check has seen yet, and checks that failed as they had to.
    let (mut unproven, mut red) = (false, Vec::new());
    for call in results {
        let result = &call["result"];
        // New problems of a file, and types that could not be checked, are for the model to judge.
        if call["ok"] != true
            || !result["newDiagnostics"].is_null()
            || result["typesChecked"] == false
            || result["syntax"]["ok"] == false
        {
            return false;
        }
        match call["tool"].as_str().unwrap_or_default() {
            "saint_run_check" => {
                let Some(check) = checks.next() else { return false };
                if result["failedAsExpected"] == true {
                    red.push(check);
                } else if result["noTestsRan"] == true {
                    return false;
                } else {
                    unproven = false;
                    red.retain(|failed| !covers(check, failed));
                }
            }
            "saint_shell" if result["output"].as_str().unwrap_or_default().is_empty() => {}
            // A preview changed nothing, and neither did a pattern that is nowhere.
            "saint_replace_in_files" if result["dryRun"] != true && result["totalMatches"] != 0 => {
                unproven = true;
            }
            "saint_write_file" | "saint_patch_lines" | "saint_patch_symbol" | "saint_patch_json" => {
                let path = result["path"].as_str().unwrap_or_default();
                let data = path.rsplit_once('.').is_some_and(|(_, ext)| DATA_FILES.contains(&ext));
                unproven |= !data;
            }
            // Anything else has something to say.
            _ => return false,
        }
    }
    batch["ok"] == true && !results.is_empty() && !unproven && red.is_empty()
}

/// Whether a check that passed includes the one that failed before: the same program in the same
/// place, with nothing that the other did not have, such as another file or filter.
fn covers(passed: &Value, failed: &Value) -> bool {
    let args = |check: &Value| check["args"].as_array().cloned().unwrap_or_default();
    let before = args(failed);
    passed["command"] == failed["command"]
        && passed["cwdSubdir"] == failed["cwdSubdir"]
        && args(passed).iter().all(|arg| before.contains(arg))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn respond(calls: usize, batch: Value, input: Value) -> Value {
        let mut reply = BatchReply::default();
        for _ in 0..calls {
            reply.on_line(&json!({ "type": "assistant", "message": { "id": "m", "content": [{ "type": "tool_use" }] } }));
        }
        let text = json!([{ "type": "text", "text": batch.to_string() }]);
        reply.respond(&json!({ "input": { "tool_input": input, "tool_response": text } }))
    }

    /// Runs `(tool, arguments, result)` as one successful batch.
    fn ends(calls: &[(&str, Value, Value)]) -> bool {
        let asked = calls.iter().map(|(tool, args, _)| json!({ "tool": tool, "arguments": args }));
        let done = calls.iter().map(|(tool, _, result)| json!({ "tool": tool, "ok": true, "result": result }));
        let batch = json!({ "ok": true, "results": done.collect::<Vec<_>>() });
        let input = json!({ "reply": "Done.", "calls": asked.collect::<Vec<_>>() });
        respond(1, batch, input)["continue"] == false
    }

    #[test]
    fn a_reply_waits_for_a_batch_that_worked_and_stands_alone() {
        let input = |reply: &str| json!({ "reply": reply, "calls": [{ "tool": "saint_run_check" }] });
        let batch = |ok: bool| json!({ "ok": ok, "results": [{ "tool": "saint_run_check", "ok": ok, "result": {} }] });
        for (calls, ok, reply, ends) in
            [(1, true, "Done.", true), (1, true, " ", false), (2, true, "Done.", false), (1, false, "Done.", false)]
        {
            assert_eq!(respond(calls, batch(ok), input(reply))["continue"] == false, ends, "{calls} {ok} {reply}");
        }
    }

    #[test]
    fn only_a_batch_that_proved_its_changes_ends_the_turn() {
        let test = |args: &[&str], result: Value| ("saint_run_check", json!({ "command": "node", "args": args }), result);
        let green = || test(&["--test"], json!({ "ok": true }));
        let red = || test(&["--test", "a.test.js"], json!({ "failedAsExpected": true }));
        let edit = |path: &str| ("saint_patch_lines", json!({}), json!({ "path": path, "syntax": { "ok": true } }));
        let replace = |matches: u32| ("saint_replace_in_files", json!({}), json!({ "dryRun": false, "totalMatches": matches }));

        assert!(ends(&[edit("a.js"), green()]));
        assert!(ends(&[red(), edit("a.js"), green()]));
        assert!(ends(&[edit("README.md"), edit("a.jsonc")]), "nothing could check these");
        assert!(ends(&[replace(2), green()]));

        assert!(!ends(&[edit("a.js")]), "no check");
        assert!(!ends(&[green(), edit("a.js")]), "edited after the check");
        assert!(!ends(&[green(), red()]), "still red");
        let other = ("saint_run_check", json!({ "command": "tsc" }), json!({ "ok": true }));
        assert!(!ends(&[red(), edit("a.js"), other]), "the test that failed did not run again");
        assert!(!ends(&[red(), edit("a.js"), test(&["--test", "b.test.js"], json!({ "ok": true }))]));
        assert!(!ends(&[edit("a.js"), test(&["--test"], json!({ "noTestsRan": true }))]));
        assert!(!ends(&[replace(0), green()]), "replaced nothing");
        for unseen in [
            ("saint_code_read", json!({}), json!({ "content": "x" })),
            ("saint_replace_in_files", json!({}), json!({ "dryRun": true, "totalMatches": 1 })),
            ("saint_shell", json!({}), json!({ "ok": true, "output": "2 files changed" })),
            ("saint_write_file", json!({}), json!({ "path": "a.md", "newDiagnostics": [{ "message": "x" }] })),
            ("saint_write_file", json!({}), json!({ "path": "a.md", "typesChecked": false })),
            ("saint_patch_lines", json!({}), json!({ "path": "a.md", "syntax": { "ok": false } })),
        ] {
            assert!(!ends(&[unseen.clone(), green()]), "{unseen:?}");
        }
    }
}
