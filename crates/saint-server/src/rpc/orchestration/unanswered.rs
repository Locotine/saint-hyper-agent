//! Messages the provider never read because their turn was stopped, or failed, before it began
//! to answer. The transcript shows them, so the next turn hands them over.

use std::io::BufRead as _;

use super::*;

/// The newest messages one turn carries over.
const MAX_CARRIED: usize = 10;

/// Puts what the user sent in vain in front of this turn's prompt, with its images and files.
/// Returns the ids of those messages.
pub(super) fn carry_over(
    req: &mut LiveTurnRequest,
    provider: &str,
    resume_id: Option<&str>,
) -> Vec<String> {
    // A native command has to start the prompt.
    if req.woken.is_some() || crate::harness_policy::is_native_slash_command(&req.prompt) {
        return Vec::new();
    }
    let messages = {
        let Some(db) = req.state.db.as_ref().and_then(|db| db.lock().ok()) else {
            return Vec::new();
        };
        match db.unanswered_user_messages_json(&req.thread_id, &req.turn_id) {
            Ok(messages) => messages,
            Err(error) => {
                tracing::warn!(%error, "could not look for unanswered messages");
                return Vec::new();
            }
        }
    };
    if messages.is_empty() {
        return Vec::new();
    }
    let read = resume_id.and_then(|id| Conversation::read(&req.state, provider, id));
    let mut messages: Vec<Value> = messages
        .into_iter()
        .filter(|message| !read.as_ref().is_some_and(|read| read.has(message)))
        .collect();
    messages.drain(..messages.len().saturating_sub(MAX_CARRIED));

    let mut images = Vec::new();
    let mut parts = Vec::new();
    let mut carried = Vec::new();
    for message in &messages {
        let mut text = message["text"].as_str().unwrap_or_default().trim().to_string();
        let mut lines = Vec::new();
        for attachment in message["attachments"].as_array().into_iter().flatten() {
            let one = std::slice::from_ref(attachment);
            match AttachmentInputs::read(&req.state.config.attachments_dir, one) {
                Ok(inputs) => {
                    let named = inputs.images.iter();
                    lines.extend(named.map(|(path, mime)| {
                        format!("- image mime={mime} path={}", path.display())
                    }));
                    lines.extend(inputs.file_lines);
                    images.extend(inputs.images);
                    req.all_attachment_paths.extend(inputs.paths);
                }
                // The message is worth more than a file that is gone.
                Err(error) => lines.push(format!("- {}", error.message)),
            }
        }
        // Sent again, as people do after a stop.
        if lines.is_empty() && req.prompt.contains(&text) {
            continue;
        }
        append_attached_files(&mut text, &lines);
        carried.extend(message["id"].as_str().map(ToString::to_string));
        parts.push(format!("<message>\n{text}\n</message>"));
    }
    if parts.is_empty() {
        return Vec::new();
    }
    images.append(&mut req.image_attachments);
    req.image_attachments = images;
    req.prompt = format!(
        "<unanswered_messages>\nThe user sent this earlier in this conversation, but the turn \
         ended before you could answer. Take it into account; the message after this block is \
         the newest and decides what to do now.\n{}\n</unanswered_messages>\n\n{}",
        parts.join("\n"),
        req.prompt
    );
    carried
}

/// The user messages in the provider's own record of the conversation.
struct Conversation(Vec<(chrono::DateTime<chrono::FixedOffset>, String)>);

impl Conversation {
    fn read(state: &AppState, provider: &str, resume_id: &str) -> Option<Self> {
        let path = crate::provider_transcripts::resolve_provider_transcript_path(
            provider,
            &json!({ "resume": resume_id, "threadId": resume_id }),
            &crate::provider_transcripts::homes_from_settings(&load_settings(state)),
            &state.config.home_dir,
        )?;
        let file = std::fs::File::open(path).ok()?;
        let lines = std::io::BufReader::new(file).lines().map_while(Result::ok);
        Some(Self(lines.filter_map(|line| user_message(&line)).collect()))
    }

    fn has(&self, message: &Value) -> bool {
        let sent = message["createdAt"].as_str().unwrap_or_default();
        let Ok(sent) = chrono::DateTime::parse_from_rfc3339(sent) else {
            return false;
        };
        let text = message["text"].as_str().unwrap_or_default().trim();
        let mut since = self.0.iter().filter(|(at, _)| *at >= sent);
        since.any(|(_, said)| said.contains(text))
    }
}

/// When a line of a Claude or Codex transcript was written and what the user says in it.
fn user_message(line: &str) -> Option<(chrono::DateTime<chrono::FixedOffset>, String)> {
    // Most lines are something else, and some are megabytes long.
    if !line.contains("\"user\"") && !line.contains("\"queued_command\"") {
        return None;
    }
    let line: Value = serde_json::from_str(line).ok()?;
    let content = if line["type"] == "user" {
        &line["message"]["content"]
    } else if line["attachment"]["type"] == "queued_command" {
        &line["attachment"]["prompt"]
    } else if line["payload"]["role"] == "user" {
        &line["payload"]["content"]
    } else {
        return None;
    };
    let said = match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => {
            let texts: Vec<&str> = blocks.iter().filter_map(|b| b["text"].as_str()).collect();
            if texts.is_empty() {
                return None;
            }
            texts.join("\n")
        }
        _ => return None,
    };
    let at = chrono::DateTime::parse_from_rfc3339(line["timestamp"].as_str()?).ok()?;
    Some((at, said))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_record_of_either_provider_tells_which_messages_were_read() {
        let lines = [
            json!({ "type": "user", "timestamp": "2026-12-26T09:00:05.000Z",
                "message": { "content": [{ "type": "text", "text": "context\n\nLook at this" }] } }),
            json!({ "type": "user", "timestamp": "2026-12-26T09:00:06.000Z",
                "message": { "content": [{ "type": "tool_result", "content": "Fix it" }] } }),
            json!({ "type": "attachment", "timestamp": "2026-12-26T09:00:07.000Z",
                "attachment": { "type": "queued_command", "prompt": "And this" } }),
            json!({ "type": "response_item", "timestamp": "2026-12-26T09:00:08.000Z",
                "payload": { "role": "user", "content": [{ "type": "input_text", "text": "From Codex" }] } }),
        ];
        let read = lines.iter().filter_map(|line| user_message(&line.to_string()));
        let read = Conversation(read.collect());
        let sent = |text: &str, at: &str| read.has(&json!({ "text": text, "createdAt": at }));
        for text in ["Look at this", "And this", "From Codex"] {
            assert!(sent(text, "2026-12-26T09:00:04.000Z"), "{text}");
        }
        assert!(!sent("Fix it", "2026-12-26T09:00:04.000Z"));
        // The same words were read before, not this time.
        assert!(!sent("Look at this", "2026-12-26T09:01:00.000Z"));
    }
}
