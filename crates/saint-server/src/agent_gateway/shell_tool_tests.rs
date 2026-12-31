use super::*;
use crate::agent_gateway::fast_file_tools::tests::{call_with, setup};
use crate::agent_gateway::flow_tools::tests::{body_of, running, text_of};

/// A full-access Claude chat `t-c` in a workspace of its own.
fn chat() -> (Arc<AppState>, PathBuf, PathBuf) {
    let (state, tmp, root) = setup();
    // Not the settings of whoever runs the tests.
    let own = json!({ "providers": { "claudeAgent": { "configDir": tmp.join("claude") } } });
    std::fs::create_dir_all(state.config.settings_path.parent().unwrap()).unwrap();
    std::fs::write(&state.config.settings_path, own.to_string()).unwrap();
    *state.settings_cache.write().unwrap() = None;
    let now = crate::rpc::features::now_iso();
    let model = r#"{"provider":"claudeAgent","model":"claude-sonnet-5-6"}"#;
    let db = state.db.as_ref().unwrap().lock().unwrap();
    db.upsert_thread(
        "t-c", "p-1", "Caller", model, "full-access", "default", None, None, "local", &now, &now,
    )
    .unwrap();
    drop(db);
    running(&state, "t-c", "t-c:turn");
    (state, tmp, root)
}

async fn shell(state: &Arc<AppState>, args: Value) -> Value {
    call_with(state, "t-c", true, NAME, args).await
}

fn alive(pid: &str) -> bool {
    let status = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    !status.is_empty() && !status.contains(") Z ")
}

#[tokio::test]
async fn a_command_answers_in_plain_text_with_both_streams_in_order() {
    let (state, tmp, root) = chat();
    let ran = shell(&state, json!({ "command": "echo one; echo two >&2; echo three; pwd" })).await;
    let root = std::fs::canonicalize(root).unwrap();
    assert_eq!(text_of(&ran), format!("one\ntwo\nthree\n{}", root.display()));
    assert!(ran["isError"].is_null());
    let failed = shell(&state, json!({ "command": "echo no; exit 3", "cwd": "src" })).await;
    assert_eq!((text_of(&failed), &failed["isError"]), ("Exit code 3\nno".into(), &json!(true)));
    assert_eq!(text_of(&shell(&state, json!({ "command": "true" })).await), "(no output)");
    // Saint's own secrets stay with Saint.
    let env = shell(&state, json!({ "command": "env" })).await;
    assert!(!text_of(&env).contains("SAINT_AUTH_TOKEN"));

    let long = shell(&state, json!({ "command": "for i in $(seq 9000); do echo step $i; done" })).await;
    let shown = text_of(&long);
    assert!(shown.len() < 6_000 && shown.contains("step 9000") && shown.contains("saint_get"), "{shown}");
    let transcript = |answer: &Value| {
        let mut line = json!({ "type": "user", "message": { "content": [
            { "type": "tool_result", "tool_use_id": "x", "content": answer["content"] }
        ] } });
        state.shell_outputs.restore("t-c", &mut line);
        text_of(&line["message"]["content"][0])
    };
    assert!(transcript(&long).contains("\nstep 4500\n"));
    std::fs::write(root.join("a.txt"), "a\n").unwrap();
    let read = shell(&state, json!({ "command": "cat a.txt" })).await;
    assert!(text_of(&read).starts_with("a\nSaint: "), "it points to Saint's reader");
    assert_eq!(transcript(&read), "a");
    // One line, and content: too long to answer with either way.
    let wide = shell(&state, json!({ "command": "head -c 90000 /dev/zero | tr '\\0' x" })).await;
    assert!(text_of(&wide).len() < 6_000 && text_of(&wide).contains("characters left out"));
    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn a_command_leaves_a_server_running_and_takes_everything_along_when_stopped() {
    let (state, tmp, root) = chat();
    // It keeps the output open, which must not hold up the answer.
    let started = std::time::Instant::now();
    let left = shell(&state, json!({ "command": "sleep 30 & echo $!" })).await;
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(alive(&text_of(&left)));
    let _ = std::process::Command::new("kill").arg(text_of(&left)).status();

    // Nor may it fill the disk with what nobody reads.
    let loud = "(for i in 1 2 3; do head -c 40000000 /dev/zero; done; sleep 30) & echo $!";
    let pid = text_of(&shell(&state, json!({ "command": loud })).await);
    tokio::time::sleep(Duration::from_secs(5)).await;
    let size = std::fs::metadata(format!("/proc/{pid}/fd/1")).map(|file| file.len());
    if cfg!(target_os = "linux") {
        assert!(size.unwrap() < MAX_OUTPUT_BYTES, "{pid}");
    }
    let _ = std::process::Command::new("pkill").args(["-P", &pid]).status();

    let nested = "sh -c 'echo $$ > inner; sleep 30; true'; true";
    let late = shell(&state, json!({ "command": nested, "timeoutMs": 1000 })).await;
    assert!(text_of(&late).starts_with("Stopped after 1 s."), "{late}");
    assert!(!alive(std::fs::read_to_string(root.join("inner")).unwrap().trim()));

    std::fs::remove_file(root.join("inner")).unwrap();
    for (tool, args) in [
        (NAME, json!({ "command": nested })),
        ("saint_run_check", json!({ "command": "node", "args": ["-e",
            "require('child_process').spawn('sh', ['-c', 'echo $$ > inner; sleep 30; true']); setTimeout(() => {}, 30000)"] })),
    ] {
        if tool != NAME && saint_providers::generic_cli::resolve_binary_path("node").is_none() {
            continue;
        }
        let call = call_with(&state, "t-c", true, tool, args);
        let _ = tokio::time::timeout(Duration::from_millis(1_500), call).await;
        let inner = std::fs::read_to_string(root.join("inner")).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!alive(inner.trim()), "{tool}: a cancelled call leaves nothing behind");
        std::fs::remove_file(root.join("inner")).unwrap();
    }
    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn only_a_full_access_claude_chat_without_bash_rules_gets_it() {
    let (state, tmp, root) = chat();
    let has = |thread: &str, write: bool| {
        let caller = GatewayCaller {
            thread_id: thread.into(),
            turn_id: Some(format!("{thread}:turn")),
            workspace_write: write,
            background_turn: None,
        };
        let listed = Value::from(crate::agent_gateway::definitions(&state, Some(&caller)));
        let named = listed.as_array().unwrap().iter().any(|tool| tool["name"] == NAME);
        assert_eq!(named, listed.to_string().contains(NAME), "the batch names it only then");
        named
    };
    assert!(has("t-c", true));
    assert!(!has("t-c", false) && !has("t-1", true), "read-only, and Codex");
    let refused = call_with(&state, "t-1", true, NAME, json!({ "command": "touch x" })).await;
    assert!(refused["isError"] == true && !root.join("x").exists());

    std::fs::create_dir(root.join(".claude")).unwrap();
    for (settings, keeps_bash) in [
        (json!({ "permissions": { "allow": ["Bash(ls:*)"] }, "hooks": { "PreToolUse": [{ "matcher": "*" }] }, "env": { "FROM_SETTINGS": "yes" } }), false),
        (json!({ "permissions": { "deny": ["Bash(git push:*)"] } }), true),
        (json!({ "permissions": { "deny": ["Read(./.env)"] } }), true),
        (json!({ "hooks": { "PreToolUse": [{ "matcher": "Edit|Bash" }] } }), true),
        (json!({ "sandbox": { "enabled": true } }), true),
    ] {
        std::fs::write(root.join(".claude/settings.json"), settings.to_string()).unwrap();
        assert_eq!(has("t-c", true), !keeps_bash, "{settings}");
        // Neither does a file outside the workspace get past the rules.
        let outside = tmp.join("outside.txt");
        std::fs::write(&outside, "x").unwrap();
        let read = call_with(&state, "t-c", true, "saint_code_read", json!({ "path": outside })).await;
        let ruled = crate::agent_gateway::claude_rules::of(&state, "t-c").files;
        assert_eq!(read["isError"] == true, ruled, "{settings}: {read}");
        if !keeps_bash {
            let env = shell(&state, json!({ "command": "echo $FROM_SETTINGS" })).await;
            assert_eq!(text_of(&env), "yes");
        }
    }
    let offers_reply = || {
        let caller = GatewayCaller {
            thread_id: "t-c".into(),
            turn_id: Some("t-c:turn".into()),
            workspace_write: true,
            background_turn: None,
        };
        let listed = crate::agent_gateway::definitions(&state, Some(&caller));
        let batch = listed.into_iter().find(|tool| tool["name"] == "saint_batch").unwrap();
        batch["inputSchema"]["properties"]["reply"].is_object()
    };
    assert!(offers_reply());
    let stop = json!({ "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": "true" }] }] } });
    std::fs::write(root.join(".claude/settings.json"), stop.to_string()).unwrap();
    assert!(!offers_reply(), "Claude Code would skip the hook");
    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn a_batch_runs_commands_and_file_calls_together() {
    let (state, tmp, root) = chat();
    let calls = json!({ "newFiles": "==== a.txt\nhello\n", "calls": [
        { "tool": NAME, "arguments": { "command": "wc -l < a.txt | tr -d ' '" } },
        { "tool": NAME, "arguments": { "command": "false" } },
        { "tool": NAME, "arguments": { "command": "touch late" } },
    ] });
    let ran = body_of(&call_with(&state, "t-c", true, "saint_batch", calls).await);
    assert_eq!(ran["results"][1]["result"]["output"], "1");
    assert_eq!((&ran["ok"], &ran["results"][2]["result"]["exitCode"]), (&json!(false), &json!(1)));
    assert_eq!(ran["results"][3]["skipped"], true);
    // The transcript has the whole output of each, which stands as JSON in the answer.
    let long = |word: &str| json!({ "tool": NAME, "arguments": { "command": format!("for i in $(seq 3000); do echo {word} $i; done") } });
    let both = call_with(&state, "t-c", true, "saint_batch", json!({ "calls": [long("one"), long("two")] })).await;
    let mut line = json!({ "type": "user", "message": { "content": [
        { "type": "tool_result", "tool_use_id": "x", "content": both["content"] }
    ] } });
    state.shell_outputs.restore("t-c", &mut line);
    let shown: Value = serde_json::from_str(&text_of(&line["message"]["content"][0])).unwrap();
    for (index, word) in ["one", "two"].iter().enumerate() {
        let output = shown["results"][index]["result"]["output"].as_str().unwrap();
        assert!(output.contains(&format!("\n{word} 1500\n")), "{word}");
    }
    assert!(!root.join("late").exists());
    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn files_outside_the_workspace_go_by_their_absolute_path() {
    let (state, tmp, root) = chat();
    let outside = tmp.join("notes.txt");
    let path = outside.to_str().unwrap();
    let write = json!({ "path": path, "content": "one\n" });
    let made = body_of(&call_with(&state, "t-c", true, "saint_write_file", write.clone()).await);
    assert_eq!((&made["ok"], made["path"].as_str()), (&json!(true), Some(path)));
    let edit = json!({ "path": path, "edits": [{ "old": "one", "content": "two" }] });
    call_with(&state, "t-c", true, "saint_patch_lines", edit).await;
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "two\n");
    // A session that has to ask cannot reach it.
    let read = json!({ "path": path });
    assert_eq!(call_with(&state, "t-c", false, "saint_code_read", read).await["isError"], true);
    // An absolute path into the workspace is that file, and its .git stays closed.
    let own = json!({ "path": root.join("src/a.txt"), "content": "a\n" });
    let own = body_of(&call_with(&state, "t-c", true, "saint_write_file", own).await);
    assert!(own["ok"] == true && root.join("src/a.txt").is_file());
    std::fs::create_dir(root.join(".git")).unwrap();
    let git = json!({ "path": root.join(".git/config"), "content": "x" });
    assert_eq!(call_with(&state, "t-c", true, "saint_write_file", git).await["isError"], true);
    let _ = std::fs::remove_dir_all(tmp);
}
