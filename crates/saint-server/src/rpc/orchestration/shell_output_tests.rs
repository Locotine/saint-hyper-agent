use super::*;

fn log(lines: usize, error_at: usize) -> String {
    let line = |n: usize| match n == error_at {
        true => "error[E0308]: mismatched types\n  --> src/lib.rs:9:5".to_string(),
        false => format!("   Compiling crate number {n} of the workspace"),
    };
    (0..lines).map(line).collect::<Vec<_>>().join("\n")
}

#[test]
fn a_long_output_keeps_its_ends_and_its_errors() {
    let full = log(400, 200);
    let (text, shown, total) = shorten(&full).unwrap();
    assert_eq!(total, 401);
    assert!(text.starts_with("   Compiling crate number 0 "));
    assert!(text.ends_with("crate number 399 of the workspace"));
    assert!(text.contains("error[E0308]: mismatched types\n  --> src/lib.rs:9:5"));
    assert_eq!(text.matches("left out …]").count(), 2);
    assert!(shown < 120 && text.len() < full.len() / 2);
    // The gaps name the lines `saint_get` returns.
    let first = text.lines().find(|line| line.contains("left out")).unwrap();
    let from: usize = first["[… lines ".len()..].split('–').next().unwrap().parse().unwrap();
    assert!(!text.contains(full.split('\n').nth(from - 1).unwrap()));
}

#[test]
fn an_output_without_much_to_leave_out_stays_whole() {
    assert!(shorten(&log(100, 0)).is_none(), "short");
    let errors = vec!["error: this one matters"; 500].join("\n");
    assert!(shorten(&errors).is_none(), "every line is an error");
    assert!(shorten(&"x".repeat(9_000)).is_none(), "one line cannot be paged");
    assert!(shorten(&log(900, 0)).is_none(), "Claude keeps this one in a file");
}

#[test]
fn commands_that_show_content_are_told_apart() {
    for command in [
        "cat src/a.ts", "cd x && sed -n 1,9p a.rs", "git diff HEAD", "git -C x show abc", "rg foo",
        "cargo test | grep FAIL", "node -e 'x'", "python - <<EOF", "ls -R", "gh pr diff 4",
        "Get-Content a.txt",
    ] {
        assert!(shows_content(command), "{command}");
    }
    for command in ["cargo build", "bun run test", "npm ci", "git push", "make -j8 all", "terraform plan"] {
        assert!(!shows_content(command), "{command}");
    }
    for command in ["cat a.ts", "cd x; sed -n 1,9p a.rs", "rtk grep foo src", "Get-Content a.txt", "cat a 2>/dev/null"] {
        assert!(reads_a_file(command), "{command}");
    }
    for command in ["cargo test | tail -5", "cat > a.txt <<EOF", "sed -i s/a/b/ x", "cat a > b", "git log", "echo cat"] {
        assert!(!reads_a_file(command), "{command}");
    }
}

#[test]
fn a_thread_that_keeps_looking_back_is_left_alone() {
    let mut thread = ThreadOutputs::default();
    let shortened = |thread: &mut ThreadOutputs, handle: &str, command: &str| {
        let handle = handle.to_string();
        thread.recent.push_back(Shortened { handle, looked_up: false });
        thread.last_command = Some(command.to_string());
    };
    shortened(&mut thread, "log:1", "cargo build");
    thread.looked_up(Some("log:1"));
    thread.looked_up(Some("log:1"));
    assert!(!thread.off, "one output, however often it is read");
    shortened(&mut thread, "log:2", "cargo test");
    thread.ran("git status");
    thread.ran("cargo test");
    assert!(!thread.off, "another command came between");
    shortened(&mut thread, "log:3", "cargo test");
    thread.ran("cargo test 2>&1 | tail -80");
    assert!(thread.off);
}

#[test]
fn the_transcript_gets_the_whole_output() {
    let outputs = ShellOutputs::default();
    let hold = |call: &str| {
        let (call, shown, full) = (call.to_string(), "short".to_string(), "whole".to_string());
        outputs.with("t", |thread| thread.held.push_back(Held { call, shown, full }));
    };
    hold("a");
    hold("b");
    let mut line = json!({
        "type": "user",
        "message": { "content": [
            { "type": "tool_result", "tool_use_id": "a", "content": "short\nwarning on stderr" },
            { "type": "tool_result", "tool_use_id": "b", "content": [{ "type": "text", "text": "short" }] },
            { "type": "tool_result", "tool_use_id": "c", "content": "short" },
        ] },
        "tool_use_result": { "stdout": "short", "stderr": "" },
    });
    outputs.restore("t", &mut line);
    let content = &line["message"]["content"];
    assert_eq!(content[0]["content"], "whole\nwarning on stderr");
    assert_eq!(content[1]["content"][0]["text"], "whole");
    assert_eq!(content[2]["content"], "short");
    assert_eq!(line["tool_use_result"]["stdout"], "whole");
    outputs.with("t", |thread| assert!(thread.held.is_empty()));
}

#[test]
fn an_edit_makes_the_next_run_a_new_question() {
    let outputs = ShellOutputs::default();
    outputs.with("t", |thread| thread.last_command = Some("cargo test".into()));
    let used = |name: &str| json!({ "type": "assistant", "message": { "content": [{ "type": "tool_use", "name": name }] } });
    outputs.restore("t", &mut used("Read"));
    outputs.with("t", |thread| assert!(thread.last_command.is_some()));
    outputs.restore("t", &mut used("mcp__saint__saint_patch_lines"));
    outputs.with("t", |thread| assert!(thread.last_command.is_none()));
}

#[test]
fn only_agents_with_saints_tools_are_sent_to_them() {
    let reach = |agent| {
        let reach = Reach::of(agent);
        (reach.ledger, reach.reader)
    };
    assert_eq!(reach(None), (true, true));
    assert_eq!(reach(Some("worker-low")), (true, true));
    assert_eq!(reach(Some("build")), (false, true));
    assert_eq!(reach(Some("my-agent")), (false, false));
}

#[test]
fn the_reminder_comes_back_now_and_then() {
    let mut thread = ThreadOutputs::default();
    let reminded = (1..=30).filter(|_| thread.reminder("cat a.ts").is_some()).count();
    assert_eq!(reminded, REMIND_AT.len());
    assert!(thread.reminder("cargo build").is_none());
}
