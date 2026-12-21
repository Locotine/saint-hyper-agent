use std::{path::PathBuf, process::Command as StdCommand, sync::Arc, time::Duration};

use saint_server::{AppState, rpc::projects_and_git};
use serde_json::{Value, json};
use uuid::Uuid;

fn temp_workspace(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("saint-{label}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create temp workspace");
    dir
}

#[tokio::test]
async fn editor_intelligence_handles_completion_definition_inlay_symbols_diagnostics_quickfix_and_rename() {
    let repo_node_modules = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../node_modules");
    if !repo_node_modules.exists() {
        // Rust-only CI workflows do not run `bun install`; skip TS worker test when node_modules is absent.
        return;
    }
    let dir = temp_workspace("editor-intel");
    let main_src = concat!(
        "import { greet } from \"./greeting\";\n",
        "\n",
        "interface Person {\n",
        "  name: string;\n",
        "  age: number;\n",
        "}\n",
        "\n",
        "const person: Person = { name: \"Ada\", age: 37 };\n",
        "const message = greet(person.name);\n",
        "console.log(message);\n",
    );
    let greeting_src = concat!(
        "import { formatGreeting } from './formatting';\n",
        "/** Say hello to a developer. */\n",
        "export function greet(name: string): string {\n",
        "  return formatGreeting(name);\n",
        "}\n",
    );
    let formatting_src = concat!(
        "export function formatGreeting(name: string): string {\n",
        "  return `Hello, ${name}`;\n",
        "}\n",
    );
    std::fs::write(
        dir.join("tsconfig.json"),
        r#"{"compilerOptions":{"strict":true,"target":"ES2022","module":"ESNext"}}"#,
    )
    .unwrap();
    std::fs::write(dir.join("main.ts"), main_src).unwrap();
    std::fs::write(dir.join("greeting.ts"), greeting_src).unwrap();
    std::fs::write(dir.join("formatting.ts"), formatting_src).unwrap();

    let state = AppState::new(None);
    let cwd = dir.to_string_lossy().to_string();
    let docs = json!([
        { "relativePath": "main.ts", "contents": main_src, "version": 1 },
        { "relativePath": "greeting.ts", "contents": greeting_src, "version": 1 },
    ]);

    // 1. Completion after `person.`
    let person_dot = main_src.find("person.name").unwrap() + "person.".len();
    let comp = state
        .editor
        .request(json!({
            "cwd": cwd,
            "relativePath": "main.ts",
            "documents": docs,
            "operation": "completion",
            "offset": person_dot,
            "length": 0,
        }))
        .await
        .expect("completion");
    let labels: Vec<&str> = comp["completions"]
        .as_array()
        .expect("completions array")
        .iter()
        .filter_map(|c| c["label"].as_str())
        .collect();
    assert!(labels.contains(&"name"), "expected 'name' completion, got {labels:?}");

    // 2. Inlay hints (`message: string`)
    let hints = state
        .editor
        .request(json!({
            "cwd": cwd,
            "relativePath": "main.ts",
            "documents": docs,
            "operation": "inlayHints",
            "offset": 0,
            "length": main_src.len(),
        }))
        .await
        .expect("inlayHints");
    let hint_texts: Vec<&str> = hints["hints"]
        .as_array()
        .expect("hints array")
        .iter()
        .filter_map(|h| h["text"].as_str())
        .collect();
    assert!(
        hint_texts.iter().any(|t| t.contains("string")),
        "expected string inlay hint, got {hint_texts:?}"
    );

    // 3. Definition on `greet(person.name)` -> greeting.ts
    let greet_pos = main_src.find("greet(person").unwrap() + 1;
    let def = state
        .editor
        .request(json!({
            "cwd": cwd,
            "relativePath": "main.ts",
            "documents": docs,
            "operation": "definition",
            "offset": greet_pos,
            "length": 0,
        }))
        .await
        .expect("definition");
    let def_files: Vec<&str> = def["locations"]
        .as_array()
        .expect("locations")
        .iter()
        .filter_map(|l| l["relativePath"].as_str())
        .collect();
    assert!(def_files.contains(&"greeting.ts"), "expected greeting.ts def, got {def_files:?}");

    // 4. Document symbols -> Person with extent
    let syms = state
        .editor
        .request(json!({
            "cwd": cwd,
            "relativePath": "main.ts",
            "documents": docs,
            "operation": "documentSymbols",
            "offset": 0,
            "length": 0,
        }))
        .await
        .expect("documentSymbols");
    let person_sym = syms["symbols"]
        .as_array()
        .expect("symbols")
        .iter()
        .find(|s| s["name"].as_str() == Some("Person"))
        .expect("Person symbol");
    assert!(person_sym["extent"].is_object(), "Person symbol missing extent");

    // 5. Diagnostics + Quick fix for `toUppercase` -> `toUpperCase`
    let broken_src = format!(
        "{main_src}\nconst broken: number = \"type error\";\n\"hello\".toUppercase();\n"
    );
    let broken_docs = json!([
        { "relativePath": "main.ts", "contents": broken_src, "version": 2 },
    ]);
    let diag = state
        .editor
        .request(json!({
            "cwd": cwd,
            "relativePath": "main.ts",
            "documents": broken_docs,
            "operation": "diagnostics",
            "offset": 0,
            "length": 0,
        }))
        .await
        .expect("diagnostics");
    let diags = diag["diagnostics"].as_array().expect("diagnostics array");
    assert!(!diags.is_empty(), "expected diagnostics for broken code");

    let typo_pos = broken_src.find("toUppercase").unwrap() + 2;
    let actions = state
        .editor
        .request(json!({
            "cwd": cwd,
            "relativePath": "main.ts",
            "documents": broken_docs,
            "operation": "codeActions",
            "offset": typo_pos,
            "length": 0,
        }))
        .await
        .expect("codeActions");
    let action_titles: Vec<&str> = actions["actions"]
        .as_array()
        .expect("actions array")
        .iter()
        .filter_map(|a| a["title"].as_str())
        .collect();
    assert!(
        action_titles.iter().any(|t| t.contains("toUpperCase")),
        "expected toUpperCase quickfix, got {action_titles:?}"
    );

    // 6. Cross-file rename `greet` -> `greetRenamed`
    let greet_decl = greeting_src.find("greet(").unwrap() + 1;
    let rename = state
        .editor
        .request(json!({
            "cwd": cwd,
            "relativePath": "greeting.ts",
            "documents": docs,
            "operation": "rename",
            "offset": greet_decl,
            "length": 0,
            "newName": "greetRenamed",
        }))
        .await
        .expect("rename");
    let edited_files: Vec<&str> = rename["edits"]
        .as_array()
        .expect("edits array")
        .iter()
        .filter_map(|e| e["relativePath"].as_str())
        .collect();
    assert!(edited_files.contains(&"greeting.ts"), "missing greeting.ts rename edit");
    assert!(edited_files.contains(&"main.ts"), "missing main.ts rename edit");

    let _ = std::fs::remove_dir_all(&dir);
}

async fn wait_for_event(
    state: &AppState,
    session_id: &str,
    after: &mut u64,
    wanted: &str,
) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let snap = state
            .editor_debug
            .poll(json!({ "sessionId": session_id, "after": *after }))
            .await
            .expect("poll");
        *after = snap["sequence"].as_u64().unwrap_or(*after);
        if let Some(events) = snap["events"].as_array() {
            if let Some(ev) = events.iter().find(|e| e["event"].as_str() == Some(wanted)) {
                return ev.clone();
            }
        }
        if tokio::time::Instant::now() >= deadline {
            let full = state
                .editor_debug
                .poll(json!({ "sessionId": session_id, "after": 0 }))
                .await
                .unwrap_or(snap);
            panic!("timed out waiting for debug event '{wanted}'; all events={full}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn editor_debug_runs_node_breakpoint_stepin_watch_and_race_step_over() {
    let dir = temp_workspace("editor-debug");
    std::fs::write(
        dir.join("debug.js"),
        "function increment(value) {\n  return value + 1;\n}\nconst answer = increment(41);\nconsole.log(answer);\nsetInterval(() => {}, 100);\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("debug-race.js"),
        "let counter = 1;\ncounter += 1;\nsetInterval(() => {}, 100);\n",
    )
    .unwrap();

    let state = AppState::new(None);
    let cwd = dir.to_string_lossy().to_string();

    // Flow 1: breakpoint on line 4 -> stepIn -> stackTrace (increment) -> scopes -> evaluate("value + 1") == "42" -> disconnect
    let started = state
        .editor_debug
        .start(json!({
            "cwd": cwd,
            "request": "launch",
            "program": "debug.js",
            "args": [],
            "port": 0,
            "stopOnEntry": false,
            "breakpoints": [{ "relativePath": "debug.js", "line": 4 }],
        }))
        .await
        .expect("debug start");
    let sid = started["sessionId"].as_str().expect("sessionId").to_string();
    let mut seq = 0u64;
    wait_for_event(&state, &sid, &mut seq, "stopped").await;

    state
        .editor_debug
        .action(json!({ "sessionId": sid, "action": "stepIn", "threadId": 1 }))
        .await
        .expect("stepIn");
    wait_for_event(&state, &sid, &mut seq, "stopped").await;

    let stack = state
        .editor_debug
        .action(json!({ "sessionId": sid, "action": "stackTrace", "threadId": 1 }))
        .await
        .expect("stackTrace");
    let frames = stack["frames"].as_array().expect("frames");
    assert_eq!(frames[0]["name"].as_str(), Some("increment"), "expected frame increment, got {frames:?}");

    let scopes = state
        .editor_debug
        .action(json!({ "sessionId": sid, "action": "scopes", "frameId": 0 }))
        .await
        .expect("scopes");
    assert!(!scopes["scopes"].as_array().expect("scopes").is_empty());

    let eval = state
        .editor_debug
        .action(json!({
            "sessionId": sid,
            "action": "evaluate",
            "frameId": 0,
            "expression": "value + 1",
            "context": "watch",
        }))
        .await
        .expect("evaluate");
    assert_eq!(eval["evaluation"]["value"].as_str(), Some("42"));

    state
        .editor_debug
        .action(json!({ "sessionId": sid, "action": "disconnect" }))
        .await
        .expect("disconnect");
    let final_snap = state
        .editor_debug
        .poll(json!({ "sessionId": sid, "after": 0 }))
        .await
        .expect("final poll");
    assert_eq!(final_snap["terminated"].as_bool(), Some(true));

    // Flow 2: stopOnEntry + step over preserves frames & scopes
    let started2 = state
        .editor_debug
        .start(json!({
            "cwd": cwd,
            "request": "launch",
            "program": "debug-race.js",
            "args": [],
            "port": 0,
            "stopOnEntry": true,
            "breakpoints": [],
        }))
        .await
        .expect("debug-race start");
    let sid2 = started2["sessionId"].as_str().expect("sessionId2").to_string();
    let mut seq2 = 0u64;
    wait_for_event(&state, &sid2, &mut seq2, "stopped").await;

    state
        .editor_debug
        .action(json!({ "sessionId": sid2, "action": "next", "threadId": 1 }))
        .await
        .expect("step over");
    wait_for_event(&state, &sid2, &mut seq2, "stopped").await;

    let stack2 = state
        .editor_debug
        .action(json!({ "sessionId": sid2, "action": "stackTrace", "threadId": 1 }))
        .await
        .expect("stackTrace2");
    assert!(!stack2["frames"].as_array().expect("frames2").is_empty());
    let scopes2 = state
        .editor_debug
        .action(json!({ "sessionId": sid2, "action": "scopes", "frameId": 0 }))
        .await
        .expect("scopes2");
    assert!(!scopes2["scopes"].as_array().expect("scopes2").is_empty());

    state
        .editor_debug
        .action(json!({ "sessionId": sid2, "action": "disconnect" }))
        .await
        .expect("disconnect2");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn editor_debug_attaches_and_honors_logpoints_and_hit_conditions() {
    let dir = temp_workspace("editor-debug-points");
    std::fs::write(
        dir.join("points.js"),
        "let total = 0;\nfor (let i = 1; i <= 5; i += 1) {\n  total += i;\n  globalThis.seen = i;\n}\nsetInterval(() => {}, 100);\n",
    )
    .unwrap();
    let state = AppState::new(None);
    let cwd = dir.to_string_lossy().to_string();

    let invalid = state
        .editor_debug
        .start(json!({
            "cwd": cwd,
            "program": "points.js",
            "breakpoints": [{ "relativePath": "points.js", "line": 4, "hitCondition": "often" }],
        }))
        .await
        .expect_err("invalid hit condition");
    assert!(invalid.message.contains("Invalid hit condition \"often\"."), "{}", invalid.message);

    // A logpoint prints without pausing; the hit condition pauses on the fourth pass only.
    let started = state
        .editor_debug
        .start(json!({
            "cwd": cwd,
            "request": "launch",
            "program": "points.js",
            "stopOnEntry": false,
            "breakpoints": [
                { "relativePath": "points.js", "line": 3, "logMessage": "i={i} `x`" },
                { "relativePath": "points.js", "line": 4, "hitCondition": ">=4" },
            ],
        }))
        .await
        .expect("debug start");
    let sid = started["sessionId"].as_str().expect("sessionId").to_string();
    let mut seq = 0u64;
    wait_for_event(&state, &sid, &mut seq, "stopped").await;
    let eval = state
        .editor_debug
        .action(json!({ "sessionId": sid, "action": "evaluate", "frameId": 0, "expression": "i" }))
        .await
        .expect("evaluate");
    assert_eq!(eval["evaluation"]["value"].as_str(), Some("4"));
    let all = state
        .editor_debug
        .poll(json!({ "sessionId": sid, "after": 0 }))
        .await
        .expect("poll");
    let output: String = all["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter(|e| e["event"] == "output")
        .filter_map(|e| e["message"].as_str().or_else(|| e["text"].as_str()))
        .collect();
    assert!(output.contains("i=1 `x`") && output.contains("i=4 `x`"), "{all}");
    state
        .editor_debug
        .action(json!({ "sessionId": sid, "action": "disconnect" }))
        .await
        .expect("disconnect");

    // Attach to a program already running under the inspector; disconnecting leaves it running.
    let mut target = tokio::process::Command::new("node")
        .arg("--inspect=127.0.0.1:0")
        .arg("-e")
        .arg("globalThis.marker = 7; setInterval(() => {}, 100);")
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn inspected node");
    let mut lines =
        tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(target.stderr.take().unwrap()));
    let port: u64 = loop {
        let line = lines.next_line().await.unwrap().expect("inspector line");
        if let Some(rest) = line.split("ws://127.0.0.1:").nth(1) {
            break rest.split('/').next().unwrap().parse().unwrap();
        }
    };
    let attached = state
        .editor_debug
        .start(json!({ "cwd": cwd, "request": "attach", "port": port }))
        .await
        .expect("attach");
    let aid = attached["sessionId"].as_str().expect("sessionId").to_string();
    state
        .editor_debug
        .action(json!({ "sessionId": aid, "action": "pause" }))
        .await
        .expect("pause");
    let mut aseq = 0u64;
    wait_for_event(&state, &aid, &mut aseq, "stopped").await;
    let marker = state
        .editor_debug
        .action(json!({ "sessionId": aid, "action": "evaluate", "frameId": 0, "expression": "globalThis.marker" }))
        .await
        .expect("evaluate marker");
    assert_eq!(marker["evaluation"]["value"].as_str(), Some("7"));
    state
        .editor_debug
        .action(json!({ "sessionId": aid, "action": "disconnect" }))
        .await
        .expect("detach");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(target.try_wait().unwrap().is_none(), "attach must not stop the program");
    let missing = state
        .editor_debug
        .start(json!({ "cwd": cwd, "request": "attach" }))
        .await
        .expect_err("attach without port");
    assert_eq!(missing.message, "Missing debug attach port.");
    let _ = target.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn projects_write_file_and_git_diff_match_contracts() {
    let dir = temp_workspace("proj-git");
    let cwd = dir.to_string_lossy().to_string();
    std::fs::write(dir.join("main.ts"), "const name = \"Ada\";\n").unwrap();
    assert!(StdCommand::new("git").args(["init", "-b", "main"]).current_dir(&dir).status().unwrap().success());
    assert!(StdCommand::new("git").args(["add", "."]).current_dir(&dir).status().unwrap().success());
    assert!(
        StdCommand::new("git")
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-m", "base"])
            .current_dir(&dir)
            .status()
            .unwrap()
            .success()
    );

    let state = Arc::new(AppState::new(None));
    let read = projects_and_git::handle(
        state.clone(),
        "projects.readFile",
        json!({ "cwd": cwd, "relativePath": "main.ts" }),
    )
    .await
    .expect("readFile");
    let v1 = read["version"].as_str().expect("version").to_string();
    assert!(v1.starts_with("sha256:"));

    // Wrong expectedVersion must be rejected
    let conflict = projects_and_git::handle(
        state.clone(),
        "projects.writeFile",
        json!({
            "cwd": cwd,
            "relativePath": "main.ts",
            "contents": "const name = \"Grace\";\n",
            "expectedVersion": "sha256:stale",
        }),
    )
    .await;
    assert!(conflict.is_err(), "expected conflict error on stale expectedVersion");

    // Matching expectedVersion succeeds and returns new version
    let written = projects_and_git::handle(
        state.clone(),
        "projects.writeFile",
        json!({
            "cwd": cwd,
            "relativePath": "main.ts",
            "contents": "const name = \"Grace\";\n",
            "expectedVersion": v1,
        }),
    )
    .await
    .expect("writeFile");
    let v2 = written["version"].as_str().expect("new version");
    assert!(v2.starts_with("sha256:"));
    assert_ne!(v2, v1);

    let status = projects_and_git::handle(state.clone(), "git.status", json!({ "cwd": cwd }))
        .await
        .expect("git.status");
    assert!(status.get("upstreamBranch").is_some());
    assert!(status.get("pr").is_some());
    assert_eq!(status["hasWorkingTreeChanges"].as_bool(), Some(true));

    let stats = projects_and_git::handle(
        state.clone(),
        "git.workingTreeDiffStats",
        json!({ "cwd": cwd, "scope": "workingTree" }),
    )
    .await
    .expect("workingTreeDiffStats");
    assert_eq!(stats["fileCount"].as_u64(), Some(1));
    assert_eq!(stats["additions"].as_u64(), Some(1));
    assert_eq!(stats["deletions"].as_u64(), Some(1));

    let diff = projects_and_git::handle(
        state.clone(),
        "git.readWorkingTreeDiff",
        json!({ "cwd": cwd, "scope": "workingTree" }),
    )
    .await
    .expect("readWorkingTreeDiff");
    assert!(diff["patch"].as_str().unwrap().contains("main.ts"));
    assert_eq!(diff["truncated"].as_bool(), Some(false));

    let branches = projects_and_git::handle(state.clone(), "git.listBranches", json!({ "cwd": cwd }))
        .await
        .expect("git.listBranches");
    assert_eq!(branches["isRepo"].as_bool(), Some(true));
    let first_branch = &branches["branches"].as_array().expect("branches")[0];
    assert_eq!(first_branch["name"].as_str(), Some("main"));
    // No origin/HEAD in this repo, so no branch is the default (matches the TS server).
    assert_eq!(first_branch["isDefault"].as_bool(), Some(false));
    assert_eq!(first_branch["isRemote"].as_bool(), Some(false));
    assert!(first_branch.get("worktreePath").is_some());

    let at_rev = projects_and_git::handle(
        state.clone(),
        "git.readFileAtRev",
        json!({ "cwd": cwd, "filePath": "main.ts", "rev": "HEAD" }),
    )
    .await
    .expect("readFileAtRev");
    assert!(at_rev["contents"].as_str().unwrap().contains("\"Ada\""));
    let head_sha = StdCommand::new("git").args(["rev-parse", "HEAD"]).current_dir(&dir).output().unwrap();
    let head_sha = String::from_utf8_lossy(&head_sha.stdout).trim().to_string();
    assert_eq!(at_rev["resolvedRev"].as_str(), Some(head_sha.as_str()));
    assert_eq!(at_rev["missing"].as_bool(), Some(false));
    assert_eq!(at_rev["truncated"].as_bool(), Some(false));

    let _ = std::fs::remove_dir_all(&dir);
}
