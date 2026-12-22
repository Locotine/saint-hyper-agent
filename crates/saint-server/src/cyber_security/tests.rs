use super::*;
use crate::rpc::server_and_provider::tests::isolated_state;
use std::time::Duration;

const PROJECT: &str = "project-1";

/// A server with one project in `<folder>/repo`.
async fn server_with_project() -> (Arc<AppState>, PathBuf, PathBuf) {
    let (state, folder) = isolated_state();
    let repo = folder.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let command = json!({
        "type": "project.create",
        "commandId": "create-project",
        "projectId": PROJECT,
        "title": "Demo",
        "workspaceRoot": repo,
        "createdAt": "2026-01-01T00:00:00.000Z",
    });
    crate::rpc::orchestration::dispatch_command(state.clone(), command)
        .await
        .unwrap();
    (state, folder, repo)
}

fn insert_run(state: &AppState, id: &str, scanners: &[&str]) {
    let run = NewAssessment {
        id,
        project_id: PROJECT,
        flow_id: None,
        threshold: "high",
        inventory: &json!({ "languages": ["Go"] }),
        categories: &[],
        steps: None,
        scanners,
    };
    db(state).unwrap().insert_cyber_assessment(&run).unwrap();
}

fn save_run(state: &AppState, assessment: &str, id: &str, status: &str) {
    let run = ScannerRun {
        id: id.into(),
        status: status.into(),
        summary: "why".into(),
        findings: 0,
        attention: None,
    };
    let db = db(state).unwrap();
    db.save_cyber_scanner_run(assessment, &run).unwrap();
}

fn found(severity: Severity) -> Finding {
    Finding {
        title: "Leak".into(),
        severity,
        category: "secrets".into(),
        file: Some("a.js".into()),
        line: Some(3),
        detail: String::new(),
        fix: String::new(),
    }
}

/// Puts a script where a fetched scanner would be, so no test downloads anything.
#[cfg(unix)]
fn install_script(state: &AppState, id: &str, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let folder = install::installed_dir(&host(state).tools, id, install::pinned());
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join(id);
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_partial_run_scans_reports_and_follows_the_board() {
    let (state, folder, repo) = server_with_project().await;
    std::fs::write(repo.join("a.js"), "x").unwrap();
    install_script(
        &state,
        "gitleaks",
        r#"while [ "$1" != --report-path ]; do shift; done
echo '[{"RuleID":"github-pat","File":"a.js","StartLine":3,"Secret":"ghp_value"}]' > "$2""#,
    );
    let payload = json!({
        "projectId": PROJECT,
        "modelSelection": { "provider": "codex", "model": "gpt-5.4" },
        "steps": ["scanner:gitleaks"],
    });
    let started = handle(&state, "cyberSecurity.start", &payload)
        .await
        .unwrap();
    assert_eq!(started["verdict"], "running");
    assert_eq!(started["steps"], json!(["scanner:gitleaks"]));

    let ask = json!({ "projectId": PROJECT });
    let mut status = Value::Null;
    for _ in 0..200 {
        status = handle(&state, "cyberSecurity.status", &ask).await.unwrap();
        if status["assessment"]["verdict"] != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(status["assessment"]["verdict"], "fail", "{status}");
    assert_eq!(status["assessment"]["counts"]["high"], 1);
    assert_eq!(status["scanners"].as_array().unwrap().len(), 1);
    assert_eq!(status["scanners"][0]["status"], "done");
    let finding = &status["findings"][0];
    assert_eq!(finding["source"], "scanner:gitleaks");
    assert!(!status.to_string().contains("ghp_value"));

    let resolve = json!({
        "projectId": PROJECT, "findingId": finding["id"], "status": "resolved",
    });
    handle(&state, "cyberSecurity.setFindingStatus", &resolve)
        .await
        .unwrap();
    let status = handle(&state, "cyberSecurity.status", &ask).await.unwrap();
    assert_eq!(status["assessment"]["verdict"], "pass");
    std::fs::remove_dir_all(folder).unwrap();
}

#[tokio::test]
async fn refuses_what_it_cannot_run() {
    let (state, folder, _) = server_with_project().await;
    let start = |project: &str, extra: Value| {
        let mut payload = json!({
            "projectId": project,
            "modelSelection": { "provider": "codex", "model": "gpt-5.4" },
        });
        payload
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let state = state.clone();
        async move {
            let result = handle(&state, "cyberSecurity.start", &payload).await;
            result.unwrap_err().message
        }
    };
    assert_eq!(
        start("missing", json!({})).await,
        "This project has no folder to assess."
    );
    assert_eq!(
        start(PROJECT, json!({ "steps": ["audit:cloud"] })).await,
        "This repo has no step: audit:cloud."
    );
    assert_eq!(
        start(PROJECT, json!({ "threshold": "huge" })).await,
        "Invalid field: threshold"
    );
    let latest = db(&state).unwrap().latest_cyber_assessment(PROJECT);
    assert!(latest.unwrap().is_none());
    std::fs::remove_dir_all(folder).unwrap();
}

#[tokio::test]
async fn nothing_that_did_not_run_reads_as_clean() {
    let (state, folder, _) = server_with_project().await;
    let assess = |id: &str| {
        let ask = status(&state, PROJECT).unwrap();
        assert_eq!(ask["assessment"]["id"], id);
        (
            ask["assessment"]["verdict"].as_str().unwrap().to_string(),
            ask["assessment"]["error"].as_str().map(str::to_string),
        )
    };
    // Cut off by a restart: no scan of this server owns it.
    insert_run(&state, "a", &["trivy"]);
    assert_eq!(
        assess("a"),
        (
            "error".into(),
            Some("Scanner failed: trivy (Interrupted by a server restart.).".into())
        )
    );
    tokio::time::sleep(Duration::from_millis(5)).await;
    insert_run(&state, "b", &["gitleaks", "trivy"]);
    let active = Active::new("b");
    assert_eq!(assess("b").0, "running");
    save_run(&state, "b", "gitleaks", "unavailable");
    save_run(&state, "b", "trivy", "unavailable");
    let note = Some("Scanners not run: gitleaks, trivy.".to_string());
    assert_eq!(assess("b"), ("error".into(), note));
    drop(active);

    // One that ran and found nothing passes, and says what did not run.
    tokio::time::sleep(Duration::from_millis(5)).await;
    insert_run(&state, "c", &["gitleaks", "trivy"]);
    let _active = Active::new("c");
    save_run(&state, "c", "gitleaks", "done");
    save_run(&state, "c", "trivy", "unavailable");
    let note = Some("Scanners not run: trivy.".to_string());
    assert_eq!(assess("c"), ("pass".into(), note));
    std::fs::remove_dir_all(folder).unwrap();
}

#[tokio::test]
async fn findings_are_stored_once_and_stay_with_their_project() {
    let (state, folder, _) = server_with_project().await;
    insert_run(&state, "a", &[]);
    {
        let db = db(&state).unwrap();
        for _ in 0..2 {
            insert_findings(&db, PROJECT, "a", None, &[found(Severity::Low)]).unwrap();
        }
        assert_eq!(db.cyber_findings("a").unwrap().len(), 1);
    }
    let change = |project: &str, status: &str| {
        let payload = json!({ "projectId": project, "findingId": "a:1", "status": status });
        set_finding_status(&state, &payload)
    };
    assert_eq!(
        change("other", "fixing").unwrap_err().message,
        "That finding no longer exists."
    );
    assert!(change(PROJECT, "gone").is_err());
    assert_eq!(change(PROJECT, "fixing").unwrap()["status"], "fixing");
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn reads_the_audit_flow() {
    let refs = |title: &str| json!([format!(r#"{{"title":"{title}","severity":"high"}}"#)]);
    let view = |run: &str, web: &str, report: Value| {
        json!({
            "run": { "status": run },
            "nodes": [
                { "nodeId": "audit-web", "status": web, "handoff": { "refs": refs("web") } },
                { "nodeId": "audit-api", "status": "settled", "handoff": { "refs": refs("api") } },
                { "nodeId": "report", "status": "settled", "handoff": report },
            ],
        })
    };
    let read = |view: &Value| {
        let (found, note) = review_of(Some(view))?;
        let titles: Vec<String> = found.into_iter().map(|finding| finding.title).collect();
        Some((titles.join(","), note.unwrap_or_default()))
    };
    let merged = json!({ "refs": refs("merged") });
    let said = |titles: &str, note: &str| Some((titles.to_string(), note.to_string()));
    assert_eq!(read(&view("running", "running", Value::Null)), None);
    assert_eq!(
        read(&view("completed", "settled", merged)),
        said("merged", "")
    );
    assert_eq!(
        read(&view("completed", "settled", Value::Null)),
        said("web,api", "")
    );
    assert_eq!(
        read(&view("failed", "failed", Value::Null)),
        said("web,api", "Not audited: web. The audit flow failed.")
    );
    assert_eq!(
        review_of(None).unwrap().1.as_deref(),
        Some("The audit flow no longer exists.")
    );
}

/// What a scanner sees from inside the real sandbox of this machine.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_sandbox_hides_credentials_and_cuts_the_network() {
    if sandbox::detect().is_none() {
        eprintln!("bubblewrap is not installed; skipped");
        return;
    }
    let folder = install::tests::scratch();
    let home = folder.join("home");
    let saint_home = folder.join("saint");
    let project = saint_home.join("worktrees/app");
    let scratch = saint_home.join("scratch");
    for file in [
        home.join(".ssh/id"),
        home.join(".config/gh/hosts.yml"),
        home.join("notes"),
        saint_home.join("state.sqlite"),
        project.join("a.js"),
        scratch.join("tmp/x"),
    ] {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "x").unwrap();
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let read_only = [project.clone()];
    let spec = sandbox::Spec {
        home: &home,
        saint_home: &saint_home,
        scratch: &scratch,
        writable: &[],
        read_only: &read_only,
        egress: None,
    };
    let (launcher, args) = sandbox::launcher(sandbox::Kind::Bwrap, &spec).unwrap();
    let script = format!(
        r#"for f in "{home}/.ssh/id" "{home}/.config/gh/hosts.yml" "{saint}/state.sqlite" \
  "{home}/notes" "{project}/a.js"; do [ -e "$f" ] && echo "sees ${{f##*/}}"; done
echo y 2>/dev/null > "{project}/a.js" && echo "wrote project"
echo y > "{scratch}/report" && echo "wrote scratch"
(exec 3<>/dev/tcp/127.0.0.1/{port}) 2>/dev/null && echo "reached the network"
ls /run | grep -v current-system
true"#,
        home = home.display(),
        saint = saint_home.display(),
        project = project.display(),
        scratch = scratch.display(),
    );
    let output = tokio::process::Command::new(launcher)
        .args(args)
        .args(["bash", "-c", &script])
        .output()
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Containers without user namespaces cannot build a sandbox at all.
    if !output.status.success() && stderr.contains("bwrap:") {
        eprintln!("bubblewrap cannot run here; skipped: {stderr}");
    } else {
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "sees notes\nsees a.js\nwrote scratch\n",
            "{stderr}"
        );
    }
    std::fs::remove_dir_all(folder).unwrap();
}
