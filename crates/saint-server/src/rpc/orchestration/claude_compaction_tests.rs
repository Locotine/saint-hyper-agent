//! Background compaction against a fake Claude that keeps transcripts like the real one:
//! `/compact` on a fork copies the conversation and adds a boundary and a summary.

use super::super::{
    claude_live::tests::{provider_fixture, Fixture, THREAD},
    load_persisted_resume_id,
};
use super::*;

const MODEL: &str = "claude-opus-5-6";

/// Prompts tell it what to report: `used N` sets the tokens in the window of 100.
const FAKE_CLAUDE: &str = r#"#!/usr/bin/env python3
import json, os, re, sys, time, uuid
args = sys.argv[1:]
log = open(__file__ + ".log", "a")
def note(kind, value):
    log.write(json.dumps([kind, os.getpid(), value]) + "\n"); log.flush()
def flag(name):
    return args[args.index(name) + 1] if name in args else None
folder = os.path.join(os.environ["CLAUDE_CONFIG_DIR"], "projects", "ws")
os.makedirs(folder, exist_ok=True)
def path(id): return os.path.join(folder, id + ".jsonl")
def out(value):
    print(json.dumps({"session_id": session, **value}), flush=True)
resume = flag("--resume")
note("launch", args)
if "--fork-session" in args:
    session = flag("--session-id")
    note("copy", {"from": resume, "to": session, "cwd": os.getcwd()})
    rows = [json.loads(l) for l in open(path(resume))]
    mode = open(__file__ + ".mode").read() if os.path.exists(__file__ + ".mode") else ""
    boundary = str(uuid.uuid4())
    with open(path(session), "w") as f:
        for row in rows: f.write(json.dumps({**row, "sessionId": session}) + "\n")
        f.flush()
        if mode == "hang": time.sleep(60)
        if mode == "answer":
            f.write(json.dumps({"type": "assistant", "uuid": "other", "sessionId": session, "message": {"content": []}}) + "\n")
        f.write(json.dumps({"type": "system", "subtype": "compact_boundary", "uuid": boundary, "sessionId": session, "compactMetadata": {"trigger": "manual"}}) + "\n")
        f.write(json.dumps({"type": "user", "uuid": "s", "parentUuid": boundary, "isCompactSummary": True, "sessionId": session, "message": {"content": "Summary."}}) + "\n")
        f.write(json.dumps({"type": "user", "uuid": "c", "sessionId": session, "message": {"content": "<command-name>/compact</command-name>"}}) + "\n")
    if mode != "nothing":
        out({"type": "system", "subtype": "compact_boundary", "compact_metadata": {"trigger": "manual", "pre_tokens": 80, "post_tokens": 10}})
    out({"type": "result", "subtype": "success", "is_error": False})
    sys.exit(0)
session = resume or str(uuid.uuid4())
if resume and (not os.path.exists(path(resume)) or os.path.exists(__file__ + ".refuse-copy") and "Summary." in open(path(resume)).read()):
    out({"type": "result", "subtype": "error_during_execution", "is_error": True, "result": "No conversation found"})
    sys.exit(1)
used, flags, started = 0, {"autoCompactEnabled": True}, False
for line in sys.stdin:
    msg = json.loads(line)
    if msg["type"] == "control_request":
        request, response = msg["request"], {}
        kind = request["subtype"]
        note("control", request)
        if kind == "get_context_usage":
            response = {"totalTokens": used, "maxTokens": 120, "autoCompactThreshold": 100, "isAutoCompactEnabled": True}
        elif kind == "get_settings":
            response = {"effective": flags}
        elif kind == "apply_flag_settings":
            flags.update(request["settings"])
        out({"type": "control_response", "response": {"subtype": "success", "request_id": msg["request_id"], "response": response}})
        continue
    text = msg["message"]["content"][-1]["text"]
    note("prompt", {"text": text, "session": session})
    if not started:
        started = True
        out({"type": "system", "subtype": "init"})
    found = re.search(r"used (\d+)", text)
    if found: used = int(found.group(1))
    answer = str(uuid.uuid4())
    with open(path(session), "a") as f:
        f.write(json.dumps({"type": "user", "uuid": str(uuid.uuid4()), "sessionId": session, "message": {"content": text}}) + "\n")
        f.write(json.dumps({"type": "assistant", "uuid": answer, "sessionId": session, "message": {"stop_reason": "end_turn", "content": []}}) + "\n")
        f.write(json.dumps({"type": "attachment", "uuid": str(uuid.uuid4()), "sessionId": session, "attachment": {"type": "date"}}) + "\n")
    out({"type": "assistant", "uuid": answer, "parent_tool_use_id": None, "message": {"id": answer, "content": [{"type": "text", "text": "re: " + text}]}})
    out({"type": "result", "subtype": "success", "is_error": False, "result": "re: " + text})
"#;

fn fixture(on: bool) -> Fixture {
    let f = provider_fixture("claudeAgent", MODEL, FAKE_CLAUDE, "full-access");
    let settings = json!({
        "backgroundCompactionEnabled": on,
        "providers": { "claudeAgent": { "binaryPath": f.cli, "configDir": f.root.join("cfg") } },
    });
    crate::rpc::server_and_provider::save_settings(&f.state, &settings).unwrap();
    f
}

impl Fixture {
    fn compactions(&self) -> &Compactions {
        &self.state.claude_processes.compactions
    }

    /// Two turns that nearly fill the window, then the end of the copy.
    async fn fill(&self) {
        self.run("used 50", json!({})).await;
        self.run("used 80", json!({})).await;
        self.settled().await;
    }

    async fn settled(&self) {
        self.wait("the copy to end", |f| !f.compactions().is_running(THREAD))
            .await;
    }

    fn mode(&self, name: &str, value: &str) {
        std::fs::write(format!("{}.{name}", self.cli.display()), value).unwrap();
    }

    fn sessions(&self) -> Vec<String> {
        let prompts = self.log("prompt").into_iter();
        prompts
            .map(|(_, prompt)| prompt["session"].as_str().unwrap().to_string())
            .collect()
    }

    fn transcripts(&self) -> Vec<String> {
        let files = std::fs::read_dir(self.root.join("cfg/projects/ws")).unwrap();
        files
            .map(|file| {
                let name = file.unwrap().file_name().into_string().unwrap();
                name.trim_end_matches(".jsonl").to_string()
            })
            .collect()
    }

    fn copies(&self) -> Vec<Value> {
        self.log("copy").into_iter().map(|(_, copy)| copy).collect()
    }
}

#[test]
fn a_copy_starts_when_the_next_turn_would_fill_the_window() {
    assert!(!is_due(60.0, 100.0, Some(10.0), 0.0));
    assert!(!is_due(80.0, 100.0, None, 0.0));
    assert!(!is_due(80.0, 100.0, Some(70.0), 0.0));
    assert!(is_due(80.0, 100.0, Some(60.0), 0.0));
    assert!(is_due(95.0, 100.0, None, 0.0));
    // What a compaction left does not count as filled.
    assert!(!is_due(80.0, 100.0, Some(50.0), 50.0));
    assert!(!is_due(80.0, 100.0, Some(50.0), 100.0));
}

#[tokio::test]
async fn the_next_turn_continues_the_compacted_copy() {
    let f = fixture(true);
    f.fill().await;
    let copies = f.copies();
    assert_eq!(copies.len(), 1);
    assert!(copies[0]["cwd"].as_str().unwrap().ends_with("/ws"));
    assert!(f.compactions().is_ready(THREAD));
    let original = f.sessions()[0].clone();
    assert_eq!(copies[0]["from"], original.as_str());
    let before = std::fs::read(f.root.join(format!("cfg/projects/ws/{original}.jsonl"))).unwrap();

    f.run("next", json!({})).await;
    f.run("after", json!({})).await;
    let copy = copies[0]["to"].as_str().unwrap();
    assert_eq!(f.sessions()[2..], [copy, copy]);
    let bound = load_persisted_resume_id(&f.state, THREAD, "claudeAgent");
    assert_eq!(bound.as_deref(), Some(copy));
    assert_eq!(
        f.payloads("context-compaction"),
        [json!({ "state": "compacted" })]
    );
    let after = std::fs::read(f.root.join(format!("cfg/projects/ws/{original}.jsonl"))).unwrap();
    assert!(before == after, "the conversation itself changed");
}

#[tokio::test]
async fn nothing_is_copied_unless_the_user_turned_it_on() {
    let f = fixture(false);
    f.fill().await;
    assert!(f.copies().is_empty());
    assert!(!f
        .log("control")
        .iter()
        .any(|(_, r)| r["subtype"] == "get_settings"));
}

#[tokio::test]
async fn settings_the_copy_would_not_follow_prevent_it() {
    for (file, text) in [
        (
            "cfg/settings.json",
            r#"{"env":{"ANTHROPIC_BASE_URL":"http://x"}}"#,
        ),
        (
            "cfg/settings.json",
            r#"{"precomputeCompactionEnabled":true}"#,
        ),
        ("ws/.claude/settings.local.json", r#"{"apiKeyHelper":"x"}"#),
        ("ws/.claude/settings.json", "not json"),
    ] {
        let f = fixture(true);
        let path = f.root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        f.fill().await;
        assert!(f.copies().is_empty(), "{file}: {text}");
    }
}

#[tokio::test]
async fn a_copy_that_went_wrong_is_deleted() {
    for mode in ["answer", "nothing"] {
        let f = fixture(true);
        f.mode("mode", mode);
        f.fill().await;
        assert_eq!(f.copies().len(), 1, "{mode}");
        assert!(!f.compactions().is_ready(THREAD), "{mode}");
        let original = f.sessions()[0].clone();
        assert_eq!(f.transcripts(), std::slice::from_ref(&original), "{mode}");
        f.run("next", json!({})).await;
        assert_eq!(f.sessions()[2], original, "{mode}");
    }
}

#[tokio::test]
async fn a_turn_that_does_not_fit_the_copy_drops_it() {
    let other =
        json!({ "modelSelection": { "provider": "claudeAgent", "model": "claude-sonnet-5-6" } });
    for (prompt, extra) in [("/context", json!({})), ("next", other)] {
        let f = fixture(true);
        f.fill().await;
        assert!(f.compactions().is_ready(THREAD));
        f.run(prompt, extra).await;
        f.settled().await;
        let original = f.sessions()[0].clone();
        assert_eq!(f.sessions()[2], original, "{prompt}");
        assert_eq!(f.transcripts(), [original], "{prompt}");
    }
}

#[tokio::test]
async fn a_turn_does_not_wait_for_a_copy_in_progress() {
    let f = fixture(true);
    f.mode("mode", "hang");
    f.run("used 50", json!({})).await;
    f.run("used 80", json!({})).await;
    f.wait("the copy to start", |f| {
        !f.copies().is_empty() && f.transcripts().len() == 2
    })
    .await;
    f.run("next", json!({})).await;
    let original = f.sessions()[0].clone();
    assert_eq!(f.sessions()[2], original);
    f.wait("the copy to be deleted", |f| {
        f.transcripts() == [original.clone()]
    })
    .await;
}

#[tokio::test]
async fn the_conversation_continues_when_claude_refuses_the_copy() {
    let f = fixture(true);
    f.fill().await;
    f.mode("refuse-copy", "");
    f.run("next", json!({})).await;
    let original = f.sessions()[0].clone();
    assert_eq!(f.sessions()[2..], *std::slice::from_ref(&original));
    assert!(f.payloads("context-compaction").is_empty());
    assert!(f.payloads("runtime.error").is_empty());
    let bound = load_persisted_resume_id(&f.state, THREAD, "claudeAgent");
    assert_eq!(bound, Some(original.clone()));
    assert_eq!(f.transcripts(), [original]);
}

#[tokio::test]
async fn dropping_the_conversation_drops_its_copy() {
    let f = fixture(true);
    f.fill().await;
    assert_eq!(f.transcripts().len(), 2);
    f.state.claude_processes.retire_and_wait(THREAD).await;
    assert_eq!(f.transcripts(), [f.sessions()[0].clone()]);
}
