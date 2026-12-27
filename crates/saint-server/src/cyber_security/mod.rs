//! Cyber Security (TypeScript `cyberSecurity/Layers/CyberSecurity.ts`): a report-only assessment of
//! one project. The model audits the areas the repo has, in a flow, while real scanners run beside
//! it; when both are done their findings give one verdict, and the board triages them.

mod assessment;
mod checklists;
mod dynamic;
mod egress;
pub(crate) mod findings;
mod install;
mod inventory;
mod parsers;
pub(crate) use parsers::percent_decode;
mod registry;
mod runner;
mod sandbox;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use futures_util::StreamExt;
use saint_sqlite::repo_cyber_security::{NewAssessment, NewFinding, ScannerRun};
use saint_sqlite::{SqliteStore, SqliteStoreError};
use serde_json::{json, Value};

use crate::rpc::features::{flow_view, start_flow_as, FlowOrigin};
use crate::rpc::validate_effort_value;
use crate::rpc_ws::RpcError;
use crate::AppState;
use assessment::REPORT_NODE_ID;
use findings::{Finding, Severity};
use inventory::Inventory;
use runner::{Host, Job, Outcome};

const SCANNERS_AT_ONCE: usize = 2;

/// Runs inside a scanner's sandbox; `None` when these are not its arguments.
pub async fn run_relay(args: &[String]) -> Option<i32> {
    if !sandbox::is_relay_command(args) {
        return None;
    }
    Some(sandbox::run_relay(args).await)
}

fn error(message: impl Into<String>) -> RpcError {
    RpcError::exception("CyberSecurityError", message)
}

fn db_error(cause: SqliteStoreError) -> RpcError {
    RpcError::new(cause.to_string())
}

fn db(state: &AppState) -> Result<MutexGuard<'_, SqliteStore>, RpcError> {
    let db = state.db.as_ref();
    let db = db.ok_or_else(|| RpcError::new("DB unavailable"))?;
    db.lock().map_err(|_| RpcError::new("DB unavailable"))
}

fn text<'a>(payload: &'a Value, field: &str) -> Result<&'a str, RpcError> {
    let value = payload[field].as_str().map(str::trim);
    value.filter(|value| !value.is_empty()).ok_or_else(|| {
        RpcError::with_code(format!("Missing required field: {field}"), "INVALID_INPUT")
    })
}

fn optional<T: serde::de::DeserializeOwned>(
    payload: &Value,
    field: &str,
) -> Result<Option<T>, RpcError> {
    serde_json::from_value(payload[field].clone())
        .map_err(|_| RpcError::with_code(format!("Invalid field: {field}"), "INVALID_INPUT"))
}

/// Assessments whose scanners this server is running right now; an unfinished scanner of any
/// other assessment was cut off by a restart.
static ACTIVE: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

struct Active(String);

impl Active {
    fn new(assessment_id: &str) -> Self {
        ACTIVE.lock().unwrap().insert(assessment_id.to_string());
        Self(assessment_id.to_string())
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        ACTIVE.lock().unwrap().remove(&self.0);
    }
}

pub(crate) async fn handle(
    state: &Arc<AppState>,
    method: &str,
    payload: &Value,
) -> Result<Value, RpcError> {
    match method {
        "cyberSecurity.status" => status(state, text(payload, "projectId")?),
        "cyberSecurity.start" => start(state, payload).await,
        "cyberSecurity.setFindingStatus" => set_finding_status(state, payload),
        _ => Err(RpcError::with_code(
            format!("Unsupported feature RPC: {method}"),
            "METHOD_NOT_FOUND",
        )),
    }
}

// ---------------------------------------------------------------------------
// Status and verdict
// ---------------------------------------------------------------------------

fn status(state: &Arc<AppState>, project_id: &str) -> Result<Value, RpcError> {
    let latest = db(state)?.latest_cyber_assessment(project_id);
    let Some(latest) = latest.map_err(db_error)? else {
        return Ok(json!({ "assessment": null, "findings": [], "scanners": [] }));
    };
    let id = latest["id"].as_str().unwrap_or_default().to_string();
    if latest["verdict"] == "running" {
        settle(state, &latest)?;
    }
    let (assessment, findings, runs) = {
        let db = db(state)?;
        (
            db.cyber_assessment(&id).map_err(db_error)?,
            db.cyber_findings(&id).map_err(db_error)?,
            db.cyber_scanner_runs(&id).map_err(db_error)?,
        )
    };
    let mut assessment = assessment.unwrap_or(latest);
    if assessment["error"].is_null() {
        assessment["error"] = json!(waiting_for_person(state, &assessment)?);
    }
    let scanners: Vec<Value> = runs
        .into_iter()
        .map(|run| {
            let label = registry::find(&run.id).map_or(run.id.as_str(), |scanner| scanner.label);
            json!({
                "id": run.id,
                "label": label,
                "status": run.status,
                "summary": run.summary,
                "findings": run.findings,
                "attention": run.attention,
            })
        })
        .collect();
    Ok(json!({ "assessment": assessment, "findings": findings, "scanners": scanners }))
}

fn area_of(node: &Value) -> &str {
    let id = node["nodeId"].as_str().unwrap_or_default();
    id.strip_prefix("audit-").unwrap_or(id)
}

/// A running audit stuck on a step that waits for a person says so instead of only "running".
fn waiting_for_person(
    state: &Arc<AppState>,
    assessment: &Value,
) -> Result<Option<String>, RpcError> {
    let flow_id = match assessment["flowId"].as_str() {
        Some(flow_id) if assessment["verdict"] == "running" => flow_id,
        _ => return Ok(None),
    };
    let view = flow_view(state, flow_id)?.unwrap_or_default();
    let nodes = view["nodes"].as_array().into_iter().flatten();
    let waiting: Vec<&Value> = nodes.filter(|node| node["status"] == "needs_you").collect();
    let Some(first) = waiting.first() else {
        return Ok(None);
    };
    let areas: Vec<&str> = waiting.iter().map(|node| area_of(node)).collect();
    Ok(Some(format!(
        "Waiting for you on: {}. {} Open Flows to continue.",
        areas.join(", "),
        first["statusReason"].as_str().unwrap_or_default()
    )))
}

/// What the finished audit flow found, and why part of the repo was not audited. `None` while it
/// still runs.
fn review_of(view: Option<&Value>) -> Option<(Vec<Finding>, Option<String>)> {
    let Some(view) = view else {
        return Some((vec![], Some("The audit flow no longer exists.".into())));
    };
    let status = view["run"]["status"].as_str().unwrap_or_default();
    if matches!(status, "running" | "paused") {
        return None;
    }
    let (report, audits): (Vec<&Value>, Vec<&Value>) = view["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .partition(|node| node["nodeId"] == REPORT_NODE_ID);
    let of_audits = || {
        audits
            .iter()
            .flat_map(|node| findings::from_refs(&node["handoff"]["refs"], area_of(node)))
            .collect()
    };
    if status == "completed" {
        let report = report.first().filter(|node| node["handoff"].is_object());
        let found = match report {
            Some(node) => findings::from_refs(&node["handoff"]["refs"], "general"),
            None => of_audits(),
        };
        return Some((found, None));
    }
    // One refused or failed area must not discard the rest: keep what the settled areas found,
    // never call the repo clean, and name what was not audited and why.
    let skipped: Vec<&str> = audits
        .iter()
        .filter(|node| node["status"] != "settled")
        .map(|node| area_of(node))
        .collect();
    let why = view["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|node| node["statusReason"].as_str().filter(|why| !why.is_empty()))
        .or_else(|| view["run"]["statusReason"].as_str())
        .map_or_else(|| format!("The audit flow {status}."), str::to_string);
    let note = if skipped.is_empty() {
        why
    } else {
        format!("Not audited: {}. {why}", skipped.join(", "))
    };
    Some((of_audits(), Some(note)))
}

/// Turns the finished audit flow and the finished scanners into findings and one verdict. It
/// waits until both are done; a slow scanner is never reported as a clean repo.
fn settle(state: &Arc<AppState>, assessment: &Value) -> Result<(), RpcError> {
    let id = assessment["id"].as_str().unwrap_or_default();
    let project_id = assessment["projectId"].as_str().unwrap_or_default();
    let active = ACTIVE.lock().unwrap().contains(id);
    if !active && !id.is_empty() {
        // What an interrupted run left behind; usually already gone.
        let _ = std::fs::remove_dir_all(folder(state).join(id));
    }
    let runs = {
        let db = db(state)?;
        if !active {
            db.fail_interrupted_cyber_scanners(id).map_err(db_error)?;
        }
        db.cyber_scanner_runs(id).map_err(db_error)?
    };
    let with_status = |status: &'static str| runs.iter().filter(move |run| run.status == status);
    if with_status("pending").chain(with_status("running")).count() > 0 {
        return Ok(());
    }
    let mut incomplete = Vec::new();
    let mut review = Vec::new();
    if let Some(flow_id) = assessment["flowId"].as_str() {
        let view = flow_view(state, flow_id)?;
        let Some((found, note)) = review_of(view.as_ref()) else {
            return Ok(());
        };
        review = found;
        incomplete.extend(note);
    }
    let failed: Vec<String> = with_status("failed")
        .map(|run| format!("{} ({})", run.id, run.summary))
        .collect();
    if !failed.is_empty() {
        incomplete.push(format!("Scanner failed: {}.", failed.join("; ")));
    }
    let not_run: Vec<&str> = with_status("unavailable")
        .map(|run| run.id.as_str())
        .collect();
    // With no audit and no scanner that ran, nothing was checked at all: that is not a pass.
    let checked = assessment["flowId"].is_string() || with_status("done").next().is_some();
    let mut note = incomplete.clone();
    if !not_run.is_empty() {
        note.push(format!("Scanners not run: {}.", not_run.join(", ")));
    }

    let db = db(state)?;
    insert_findings(&db, project_id, id, None, &review)?;
    let verdict = match verdict_of(&db, id, assessment)? {
        "pass" if !checked || !incomplete.is_empty() => "error",
        verdict => verdict,
    };
    let note = note.join(" ");
    db.finish_cyber_assessment(id, verdict, (!note.is_empty()).then_some(note.as_str()))
        .map_err(db_error)
}

fn verdict_of(
    db: &SqliteStore,
    assessment_id: &str,
    assessment: &Value,
) -> Result<&'static str, RpcError> {
    let findings = db.cyber_findings(assessment_id).map_err(db_error)?;
    let text = |finding: &'_ Value, field: &str| finding[field].as_str().unwrap_or("").to_string();
    let pairs: Vec<(String, String)> = findings
        .iter()
        .map(|finding| (text(finding, "severity"), text(finding, "status")))
        .collect();
    Ok(findings::verdict(
        pairs.iter().map(|(a, b)| (a.as_str(), b.as_str())),
        assessment["threshold"].as_str().unwrap_or_default(),
    ))
}

/// `scanner` is `None` for the model's review.
fn insert_findings(
    db: &SqliteStore,
    project_id: &str,
    assessment_id: &str,
    scanner: Option<&str>,
    findings: &[Finding],
) -> Result<(), RpcError> {
    let prefix = match scanner {
        Some(scanner) => format!("{assessment_id}:{scanner}"),
        None => assessment_id.to_string(),
    };
    let source = scanner.map_or("review".to_string(), |id| format!("scanner:{id}"));
    let rows: Vec<NewFinding> = findings
        .iter()
        .enumerate()
        .map(|(index, finding)| NewFinding {
            id: format!("{prefix}:{}", index + 1),
            title: &finding.title,
            severity: finding.severity.as_str(),
            category: &finding.category,
            file: finding.file.as_deref(),
            line: finding.line,
            detail: &finding.detail,
            fix: &finding.fix,
        })
        .collect();
    db.insert_cyber_findings(project_id, assessment_id, &source, &rows)
        .map_err(db_error)
}

fn set_finding_status(state: &Arc<AppState>, payload: &Value) -> Result<Value, RpcError> {
    let project_id = text(payload, "projectId")?;
    let finding_id = text(payload, "findingId")?;
    let status = text(payload, "status")?;
    if !matches!(status, "open" | "triaging" | "fixing" | "resolved") {
        return Err(RpcError::with_code(
            "Invalid field: status",
            "INVALID_INPUT",
        ));
    }
    let db = db(state)?;
    let finding = db
        .set_cyber_finding_status(
            project_id,
            finding_id,
            status,
            payload["fixThreadId"].as_str(),
        )
        .map_err(db_error)?
        .ok_or_else(|| error("That finding no longer exists."))?;
    // The gate follows the board: resolving the last blocking finding turns the verdict to pass.
    let assessment_id = finding["assessmentId"].as_str().unwrap_or_default();
    if let Some(assessment) = db.cyber_assessment(assessment_id).map_err(db_error)? {
        let verdict = verdict_of(&db, assessment_id, &assessment)?;
        db.set_cyber_verdict(assessment_id, verdict)
            .map_err(db_error)?;
    }
    Ok(finding)
}

// ---------------------------------------------------------------------------
// Starting
// ---------------------------------------------------------------------------

async fn start(state: &Arc<AppState>, payload: &Value) -> Result<Value, RpcError> {
    let project_id = text(payload, "projectId")?;
    let selection = &payload["modelSelection"];
    let steps: Option<Vec<String>> = optional(payload, "steps")?;
    let request: Option<dynamic::Request> = optional(payload, "dynamicScan")?;
    let threshold: Option<String> = optional(payload, "threshold")?;
    let threshold = threshold.as_deref().unwrap_or("high");
    if Severity::parse(threshold).is_none() {
        return Err(RpcError::with_code(
            "Invalid field: threshold",
            "INVALID_INPUT",
        ));
    }
    if steps.as_ref().is_some_and(Vec::is_empty) {
        return Err(error("Select at least one step to run."));
    }

    // Two clicks, or two windows, start one run.
    static STARTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _starting = STARTING.lock().await;
    let (latest, project) = {
        let db = db(state)?;
        (
            db.latest_cyber_assessment(project_id).map_err(db_error)?,
            db.get_project_json(project_id).map_err(db_error)?,
        )
    };
    if let Some(running) = latest.filter(|latest| latest["verdict"] == "running") {
        return Ok(running);
    }
    let root = project
        .as_ref()
        .and_then(|project| project["workspaceRoot"].as_str())
        .filter(|root| !root.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| error("This project has no folder to assess."))?;
    let scanned = root.clone();
    let inventory = tokio::task::spawn_blocking(move || inventory::detect(&scanned))
        .await
        .map_err(|cause| error(cause.to_string()))?
        .map_err(|cause| error(format!("Could not scan the repository. {cause}")))?;
    let (categories, scanners) = assessment::narrow(
        steps.as_deref(),
        assessment::categories(&inventory),
        registry::applicable(&inventory),
    )
    .map_err(error)?;
    validate_effort_value(selection, "Cyber Security assessment")?;

    // The model reviews the areas the repo has; the scanners run beside it.
    let mut flow_id = None;
    if !categories.is_empty() {
        let spec = assessment::build_flow("Cyber Security assessment", &inventory, &categories);
        let flow = json!({
            "projectId": project_id,
            "spec": spec.to_string(),
            "modelSelection": selection,
            "runtimeMode": "auto",
        });
        let origin = FlowOrigin {
            started_by: "user".into(),
            capability_ceiling: None,
            nesting_depth: 0,
        };
        let view = start_flow_as(state, &flow, &origin).await?;
        flow_id = view["run"]["id"].as_str().map(str::to_string);
    }
    let assessment_id = uuid::Uuid::new_v4().to_string();
    let active = Active::new(&assessment_id);
    let created = {
        let db = db(state)?;
        db.insert_cyber_assessment(&NewAssessment {
            id: &assessment_id,
            project_id,
            flow_id: flow_id.as_deref(),
            threshold,
            inventory: &json!(inventory),
            categories: &categories,
            steps: steps.as_deref(),
            scanners: &scanners,
        })
        .map_err(db_error)?;
        db.cyber_assessment(&assessment_id).map_err(db_error)?
    };
    if !scanners.is_empty() {
        let scan = Scan {
            state: state.clone(),
            project_id: project_id.to_string(),
            root,
            inventory,
            request,
            host: host(state),
            _active: active,
        };
        tokio::spawn(async move { scan.run(&scanners).await });
    }
    created.ok_or_else(|| error("Could not read the assessment."))
}

fn folder(state: &AppState) -> PathBuf {
    state.config.state_dir.join("cyber-security")
}

fn host(state: &AppState) -> Host {
    let folder = folder(state);
    Host {
        home: saint_providers::generic_cli::resolve_user_home(),
        saint_home: state.config.base_dir.clone(),
        tools: folder.join("tools"),
        caches: folder.join("home"),
        sandbox: sandbox::detect(),
        pins: install::pinned().clone(),
        download: install::official(),
    }
}

/// The scanners of one assessment, run in the background.
struct Scan {
    state: Arc<AppState>,
    project_id: String,
    root: PathBuf,
    inventory: Inventory,
    request: Option<dynamic::Request>,
    host: Host,
    _active: Active,
}

impl Scan {
    async fn run(&self, scanners: &[&str]) {
        let scratch = folder(&self.state).join(&self._active.0);
        futures_util::stream::iter(scanners)
            .for_each_concurrent(SCANNERS_AT_ONCE, |id| self.run_one(id, &scratch))
            .await;
        if let Err(cause) = std::fs::remove_dir_all(&scratch) {
            if cause.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%cause, "Could not remove a scanner's temporary folder");
            }
        }
    }

    async fn run_one(&self, id: &str, scratch: &Path) {
        let Some(scanner) = registry::find(id) else {
            return;
        };
        let mut run = ScannerRun {
            id: id.to_string(),
            status: "running".into(),
            summary: String::new(),
            findings: 0,
            attention: None,
        };
        self.save(&run, &[]);
        let job = Job {
            root: &self.root,
            inventory: &self.inventory,
            scratch,
            dynamic: None,
        };
        let outcome = match (&self.request, scanner.dynamic) {
            (_, false) => runner::run(scanner, &self.host, &job).await,
            (Some(request), true) => {
                let project_id = &self.project_id;
                dynamic::run(&self.state, project_id, scanner, &self.host, &job, request).await
            }
            // An active attack on the app needs the person's confirmation for this very run.
            (None, true) => Outcome::unavailable(
                "Not requested for this run: confirm it in the Cyber Security view to scan the app.",
            ),
        };
        run.status = outcome.status.as_str().into();
        run.summary = outcome.summary;
        run.findings = i64::try_from(outcome.findings.len()).unwrap_or(i64::MAX);
        run.attention = outcome.attention;
        self.save(&run, &outcome.findings);
    }

    fn save(&self, run: &ScannerRun, findings: &[Finding]) {
        let assessment_id = &self._active.0;
        let saved = db(&self.state).and_then(|db| {
            insert_findings(
                &db,
                &self.project_id,
                assessment_id,
                Some(&run.id),
                findings,
            )?;
            db.save_cyber_scanner_run(assessment_id, run)
                .map_err(db_error)
        });
        if let Err(cause) = saved {
            tracing::warn!(scanner = %run.id, message = %cause.message, "Could not save a scanner run");
        }
    }
}

#[cfg(test)]
mod tests;
