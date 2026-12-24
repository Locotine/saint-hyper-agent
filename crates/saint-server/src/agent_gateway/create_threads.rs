//! `saint_create_threads` and `saint_create_thread`: TypeScript `creationCoordinator.ts`, the
//! durable exactly-once creation saga, and `startupRecovery.ts`.
//!
//! One caller turn commits at most one creation plan. The plan is reserved in
//! `agent_gateway_operations` before anything is created, every created resource has a
//! deterministic id, and a failure after dispatch began deletes the created threads and removes
//! the operation's own worktrees (only while their ownership proof still holds). A retry with the
//! same request id replays the stored result; nothing ever creates replacements.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::automation_tools::{db_read, hub_role, privilege, require_thread_shell, HubRole};
use super::creation_input::{
    agent_creation_ids, canonical_json, decode_create_threads_input, prompt_title_fallback,
    stable_gateway_digest,
};
use super::external::ExternalClient;
use super::tool_input::{read_record, read_string};
use super::{
    assert_caller_turn_active, load_tools, GatewayCaller, GatewayError, GatewayTool, ToolFailure,
    ToolGroup,
};
use crate::provider_instances::PROVIDER_KINDS;
use crate::worktree_ownership::{self, OwnershipProof};
use crate::AppState;
use saint_sqlite::repo_agent_gateway::{
    GatewayOperationRow, GatewayReservation, NewGatewayOperation,
};
use saint_sqlite::repo_external_mcp::{
    ExternalCompletion, ExternalReservation, NewExternalOperation,
};
use saint_sqlite::{SqliteStore, SqliteStoreError};

type ToolResult = Result<Value, ToolFailure>;

/// TypeScript `CREATION_REPLAY_WAIT_MS`.
const CREATION_REPLAY_WAIT_MS: u64 = 60_000;
/// TypeScript `WORKTREE_BRANCH_PREFIX`.
const WORKTREE_BRANCH_PREFIX: &str = "saint";

const OPERATION_FAILED_REPLAY: &str =
    "The original thread-creation operation failed; it will not create replacement threads.";
const CREATION_PLAN_LOCKED: &str = "This caller turn already committed a different thread-creation plan. A new user turn is required for another plan.";

/// Who a creation runs for (TypeScript `GatewayCreationContext`).
pub(super) enum CreationContext {
    /// A provider session's tool call, bound to its active turn.
    Session(GatewayCaller),
    /// The Hub queue starting one admitted work item for its coordinator.
    HubWork {
        coordinator_thread_id: String,
        record: Value,
        batch_id: String,
        inherited_runtime_mode: Option<String>,
    },
    /// An external MCP integration creating one task.
    External(Arc<ExternalClient>),
}

/// Where a creation's durable record lives (TypeScript `CreationOperationStore`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OperationStore {
    Gateway,
    External,
}

type StoreResult<T> = Result<T, SqliteStoreError>;

impl OperationStore {
    fn creation_source(self) -> &'static str {
        match self {
            Self::Gateway => "saint_mcp",
            Self::External => "external_mcp",
        }
    }

    fn list_non_terminal(self, db: &SqliteStore) -> StoreResult<Vec<GatewayOperationRow>> {
        match self {
            Self::Gateway => db.list_non_terminal_gateway_operations(),
            Self::External => db.list_non_terminal_external_mcp_operations(),
        }
    }

    fn by_id(self, db: &SqliteStore, id: &str) -> StoreResult<Option<GatewayOperationRow>> {
        match self {
            Self::Gateway => db.gateway_operation_by_id(id),
            Self::External => db.external_mcp_operation_by_id(id),
        }
    }

    fn mark_dispatching(self, db: &SqliteStore, id: &str) -> StoreResult<bool> {
        match self {
            Self::Gateway => db.mark_gateway_operation_dispatching(id, &now()),
            Self::External => db.mark_external_mcp_operation_dispatching(id, &now()),
        }
    }

    fn replace_plan(self, db: &SqliteStore, id: &str, old: &str, new: &str) -> StoreResult<bool> {
        match self {
            Self::Gateway => db.replace_dispatching_gateway_plan(id, old, new, &now()),
            Self::External => db.replace_dispatching_external_mcp_plan(id, old, new, &now()),
        }
    }

    fn mark_compensating(self, db: &SqliteStore, id: &str) -> StoreResult<()> {
        match self {
            Self::Gateway => db.mark_gateway_operation_compensating(id, &now()),
            Self::External => db.mark_external_mcp_operation_compensating(id, None, &now()),
        }
    }

    fn record_compensation_failure(
        self,
        db: &SqliteStore,
        id: &str,
        error: &str,
    ) -> StoreResult<()> {
        match self {
            Self::Gateway => db.record_gateway_compensation_failure(id, error, &now()),
            Self::External => db.mark_external_mcp_operation_compensating(id, Some(error), &now()),
        }
    }

    fn fail(self, db: &SqliteStore, id: &str, error: &str) -> StoreResult<()> {
        match self {
            Self::Gateway => db.fail_gateway_operation(id, error, &now()),
            Self::External => db.fail_external_mcp_operation(id, error, &now()),
        }
    }
}

impl CreationContext {
    /// The thread, or the integration, the plan belongs to.
    fn principal_id(&self) -> &str {
        match self {
            Self::Session(caller) => &caller.thread_id,
            Self::HubWork {
                coordinator_thread_id,
                ..
            } => coordinator_thread_id,
            Self::External(client) => client.integration_id(),
        }
    }

    fn store(&self) -> OperationStore {
        match self {
            Self::External(_) => OperationStore::External,
            Self::Session(_) | Self::HubWork { .. } => OperationStore::Gateway,
        }
    }

    fn external(&self) -> Option<&ExternalClient> {
        match self {
            Self::External(client) => Some(client),
            Self::Session(_) | Self::HubWork { .. } => None,
        }
    }

    fn work_item_id(&self) -> Option<&str> {
        match self {
            Self::Session(_) | Self::External(_) => None,
            Self::HubWork { record, .. } => record["id"].as_str(),
        }
    }

    /// The operation's turn scope: the session's turn, or `hub-work:<id>`.
    fn caller_turn_id(&self) -> Option<String> {
        match self {
            Self::Session(caller) => caller.turn_id.clone(),
            Self::HubWork { .. } => self.work_item_id().map(|id| format!("hub-work:{id}")),
            Self::External(_) => None,
        }
    }

    fn principal_kind(&self) -> &'static str {
        match self {
            Self::Session(_) => "provider-session",
            Self::HubWork { .. } => "hub-work",
            Self::External(_) => "external-client",
        }
    }

    /// The turn created threads name as their source.
    fn source_turn_id(&self) -> Option<String> {
        match self {
            Self::Session(caller) => caller.turn_id.clone(),
            Self::HubWork { record, .. } => record["delegationTurnId"]
                .as_str()
                .or(record["sourceMessages"][0]["turnId"].as_str())
                .map(ToString::to_string),
            Self::External(_) => None,
        }
    }

    /// TypeScript `assertAuthority`: the session's turn is still running, or the Hub may
    /// still start this item.
    fn assert_authority(&self, state: &AppState) -> Result<(), ToolFailure> {
        match self {
            Self::Session(caller) => Ok(assert_caller_turn_active(state, caller)?),
            Self::HubWork { record, .. } => super::hub_work::assert_work_authority(state, record),
            Self::External(client) => client.assert_active(state),
        }
    }
}

pub(super) fn tools() -> Vec<GatewayTool> {
    load_tools(include_str!("create_thread_tools.json"), ToolGroup::Create)
}

pub(super) async fn call(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    name: &str,
    args: &Value,
) -> ToolResult {
    match name {
        "saint_create_threads" => {
            let input = decode_create_threads_input(args)?;
            create_with_hub_queue(state, caller, input).await
        }
        "saint_create_thread" => create_thread(state, caller, args).await,
        other => Err(format!("Unknown Saint tool \"{other}\".").into()),
    }
}

/// The single-thread form: builds a one-entry plan and returns that thread with the
/// operation's identity.
async fn create_thread(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let target = match read_record(args, "target")? {
        Some(target) => target.clone(),
        None => {
            let provider = read_string(args, "provider", true)?.unwrap_or_default();
            if !PROVIDER_KINDS.contains(&provider.as_str()) {
                return Err(format!(
                    "Unknown provider \"{provider}\". Supported providers: {}.",
                    PROVIDER_KINDS.join(", ")
                )
                .into());
            }
            // TypeScript `buildModelSelection` without a fallback selection.
            let model = match read_string(args, "model", false)? {
                Some(model) => model,
                None => crate::rpc::features::flow_fallback_model(&provider)
                .map(ToString::to_string)
                .ok_or_else(|| {
                    ToolFailure::Text(format!(
                        "Provider \"{provider}\" has no default model; pass an explicit \"model\" argument."
                    ))
                })?,
            };
            let mut target = json!({ "provider": provider, "model": model });
            if let Some(options) = read_record(args, "options")? {
                target["options"] = options.clone();
            }
            target
        }
    };
    let mut spec = json!({
        "prompt": read_string(args, "prompt", true)?.unwrap_or_default(),
        "target": target,
    });
    for key in [
        "title",
        "contextMessageIds",
        "taskKey",
        "routingReason",
        "projectId",
        "environment",
        "baseRef",
        "baseBranch",
        "branchName",
        "runtimeMode",
        "notifyCreatorOnComplete",
    ] {
        if let Some(value) = args.get(key).filter(|v| !v.is_null()) {
            spec[key] = value.clone();
        }
    }
    let input = decode_create_threads_input(&json!({
        "requestId": read_string(args, "requestId", true)?.unwrap_or_default(),
        "threads": [spec],
    }))?;
    let batch = create_with_hub_queue(state, caller, input).await?;
    if batch.get("workItems").is_some() {
        return Ok(batch);
    }
    let mut single = json!({
        "operationId": batch["operationId"],
        "requestId": batch["requestId"],
    });
    if let Some(Value::Object(thread)) = batch["threads"].get(0) {
        for (key, value) in thread {
            single[key] = value.clone();
        }
    }
    Ok(single)
}

/// TypeScript `createWithHubQueue`: a hub coordinator's creations go through the Hub work
/// queue; every other provider session runs the saga directly.
async fn create_with_hub_queue(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    input: Value,
) -> ToolResult {
    let caller_shell = require_thread_shell(state, &caller.thread_id)?;
    if let HubRole::Coordinator(hub) = hub_role(state, &caller_shell)? {
        return super::hub_work::submit(state, caller, &caller_shell, &hub, &input).await;
    }
    run_detached(state, CreationContext::Session(caller.clone()), input).await
}

/// Runs the saga as its own task: a cancelled MCP request must not stop it halfway, so a
/// claimed plan always completes or compensates.
pub(super) async fn run_detached(
    state: &Arc<AppState>,
    context: CreationContext,
    input: Value,
) -> ToolResult {
    let task_state = state.clone();
    tokio::spawn(async move { run(&task_state, &context, input).await })
        .await
        .map_err(|e| ToolFailure::Text(format!("Thread creation stopped unexpectedly: {e}")))?
}

// ---------------------------------------------------------------------------------------------
// Per-plan locks
// ---------------------------------------------------------------------------------------------

type PlanLocks = Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>;

fn plan_locks() -> &'static PlanLocks {
    static LOCKS: std::sync::OnceLock<PlanLocks> = std::sync::OnceLock::new();
    LOCKS.get_or_init(Default::default)
}

/// TypeScript `withCreationPlanLock`: one creation at a time per caller turn.
async fn with_plan_lock<T>(key: String, work: impl std::future::Future<Output = T>) -> T {
    let lock = plan_locks()
        .lock()
        .map(|mut locks| locks.entry(key.clone()).or_default().clone())
        .unwrap_or_default();
    let outcome = {
        let _guard = lock.lock().await;
        work.await
    };
    if let Ok(mut locks) = plan_locks().lock() {
        // Two references remain when no other request waits: the map's and this one.
        if locks.get(&key).is_some_and(|l| Arc::strong_count(l) <= 2) {
            locks.remove(&key);
        }
    }
    outcome
}

// ---------------------------------------------------------------------------------------------
// The saga
// ---------------------------------------------------------------------------------------------

/// One entry of the prepared plan.
struct Prepared {
    index: usize,
    spec: Value,
    project_id: String,
    workspace_root: String,
    target: Value,
    environment: &'static str,
    runtime_mode: String,
    title: String,
    project_scripts: Value,
    worktree_ref: Option<String>,
    copy_changes_from: Option<String>,
    new_branch: Option<String>,
    planned_worktree_path: Option<String>,
    ids: Value,
}

impl Prepared {
    fn id(&self, key: &str) -> String {
        self.ids[key].as_str().unwrap_or_default().to_string()
    }
}

/// A worktree this request created, and its proof once recorded.
struct CreatedWorktree {
    cwd: String,
    path: String,
    branch: Option<String>,
    proof: Option<OwnershipProof>,
}

fn now() -> String {
    crate::rpc::features::now_iso()
}

fn db_write<T>(
    state: &AppState,
    write: impl FnOnce(&saint_sqlite::SqliteStore) -> Result<T, saint_sqlite::SqliteStoreError>,
) -> Result<T, ToolFailure> {
    db_read(state, write)
}

fn failure_text(failure: &ToolFailure) -> String {
    match failure {
        ToolFailure::Text(text) => text.clone(),
        ToolFailure::Gateway(error) => error.message.clone(),
    }
}

fn parse_json(text: Option<&str>) -> Value {
    text.and_then(|t| serde_json::from_str(t).ok())
        .unwrap_or(Value::Null)
}

fn stored_result(operation: &GatewayOperationRow) -> Value {
    match parse_json(operation.result_json.as_deref()) {
        Value::Null => json!({}),
        result => result,
    }
}

fn operation_failed(operation: &GatewayOperationRow) -> ToolFailure {
    GatewayError::new(
        "operation_failed",
        OPERATION_FAILED_REPLAY,
        Some(json!({
            "operationId": operation.operation_id,
            "error": parse_json(operation.error_json.as_deref()),
        })),
    )
    .into()
}

fn plan_locked(operation: &GatewayOperationRow) -> ToolFailure {
    GatewayError::new(
        "creation_plan_locked",
        CREATION_PLAN_LOCKED,
        Some(json!({
            "operationId": operation.operation_id,
            "requestId": operation.request_id,
            "requestedCount": operation.requested_count,
            "status": operation.status,
        })),
    )
    .into()
}

fn idempotency_conflict(request_id: &str, operation_id: &str) -> ToolFailure {
    GatewayError::new(
        "idempotency_conflict",
        format!("Request id \"{request_id}\" was already used with a different creation plan."),
        Some(json!({ "operationId": operation_id })),
    )
    .into()
}

/// TypeScript `awaitCreationReplay`: waits for the request that owns the plan to finish.
async fn await_replay(
    state: &AppState,
    context: &CreationContext,
    operation_id: &str,
) -> ToolResult {
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_millis(CREATION_REPLAY_WAIT_MS);
    let store = context.store();
    let mut operation = db_read(state, |db| store.by_id(db, operation_id))?;
    while operation
        .as_ref()
        .is_some_and(|op| op.status != "completed" && op.status != "failed")
        && std::time::Instant::now() < deadline
    {
        context.assert_authority(state)?;
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        operation = db_read(state, |db| store.by_id(db, operation_id))?;
    }
    context.assert_authority(state)?;
    match operation {
        Some(op) if op.status == "completed" => Ok(stored_result(&op)),
        Some(op) if op.status == "failed" => Err(operation_failed(&op)),
        other => Err(GatewayError::new(
            "operation_failed",
            "The original thread-creation operation is still in progress. Retry only with the same request id; Saint will not create replacement threads.",
            Some(json!({
                "operationId": operation_id,
                "status": other.map_or("missing".to_string(), |op| op.status),
            })),
        )
        .into()),
    }
}

/// TypeScript `parsePullRequestSelector`: `#N` or a GitHub pull-request URL.
fn pull_request_selector(reference: &str) -> Option<(u64, Option<String>)> {
    static URL: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let url = URL.get_or_init(|| {
        regex::Regex::new(r"(?i)^https?://github\.com/[^/\s]+/[^/\s]+/pull/(\d+)(?:[/?#].*)?$")
            .expect("valid pattern")
    });
    let trimmed = reference.trim();
    let (raw, is_url) = match trimmed.strip_prefix('#') {
        Some(rest) if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) => (rest, false),
        _ => (url.captures(trimmed)?.get(1)?.as_str(), true),
    };
    // JavaScript `Number.isSafeInteger`.
    let number = raw
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0 && *n < (1 << 53))?;
    if !is_url {
        return Some((number, None));
    }
    let repository = worktree_ownership::github_name_with_owner_from_pull_request(trimmed)?;
    Some((number, Some(repository)))
}

pub(super) fn git_stdout(cwd: &Path, args: &[&str]) -> Result<String, String> {
    saint_git::run_git_with_env(cwd, args, None)
        .map(|out| out.trim().to_string())
        .map_err(|e| e.to_string())
}

/// Resolves the commit a worktree starts from: a local ref, or a fetched pull-request head.
async fn resolve_worktree_ref(
    source_cwd: String,
    workspace_root: String,
    requested: String,
) -> Result<String, ToolFailure> {
    let requested_c = requested.clone();
    let outcome = tokio::task::spawn_blocking(move || match pull_request_selector(&requested_c) {
        None => git_stdout(
            Path::new(&source_cwd),
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{requested_c}^{{commit}}"),
            ],
        ),
        Some((number, repository)) => worktree_ownership::fetch_pull_request_commit(
            Path::new(&workspace_root),
            number,
            repository.as_deref(),
            None,
        ),
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r)
    .and_then(|commit| {
        if commit.is_empty() {
            Err("git returned an empty commit id".to_string())
        } else {
            Ok(commit)
        }
    });
    outcome.map_err(|error| {
        format!("Git revision \"{requested}\" is unavailable. Pass a local ref/commit, #PR, or GitHub pull-request URL. {error}").into()
    })
}

/// TypeScript `interactionModeForGatewayTarget`.
fn interaction_mode(target: &Value) -> &'static str {
    if target["provider"] == "opencode" && target["options"]["agent"] == "plan" {
        "plan"
    } else {
        "default"
    }
}

/// TypeScript `autoRuntimeModeSelectionIssue(...) !== null`: Auto runs only on Codex, Claude
/// Code (models confirmed to support it) and Antigravity.
fn auto_mode_unsupported(mode: &str, target: &Value) -> bool {
    if mode != "auto" {
        return false;
    }
    match target["provider"].as_str() {
        Some("codex" | "antigravity") => false,
        Some("claudeAgent") => target["supportsAutoMode"] != true,
        _ => true,
    }
}

/// Prepares one plan entry: project, target, environment, runtime mode and worktree source.
async fn prepare(
    state: &Arc<AppState>,
    context: &CreationContext,
    caller_shell: &Value,
    operation_id: &str,
    availabilities: &HashMap<&'static str, super::target::ProviderAvailability>,
    index: usize,
    spec: &Value,
) -> Result<Prepared, ToolFailure> {
    let caller_project = caller_shell["projectId"].as_str().unwrap_or_default();
    let project_id = spec["projectId"]
        .as_str()
        .unwrap_or(caller_project)
        .to_string();
    if let Some(client) = context.external() {
        client.assert_project(&project_id)?;
    }
    let project = super::visible_project(state, &project_id)?
        .ok_or_else(|| format!("Project \"{project_id}\" was not found."))?;
    let workspace_root = project["workspaceRoot"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let provider = spec["target"]["provider"].as_str().unwrap_or_default();
    let target = super::target::resolve_with(
        state,
        &spec["target"],
        availabilities.get(provider),
        Some(&workspace_root),
        true,
    )
    .await?;
    let external_policy = context
        .external()
        .map(|client| {
            client.runtime_policy(spec["environment"].as_str(), spec["runtimeMode"].as_str())
        })
        .transpose()?;
    let caller_in_worktree = caller_shell["envMode"] == "worktree";
    let environment = match (&external_policy, spec["environment"].as_str()) {
        (Some((environment, _)), _) => environment,
        (None, Some("local")) => "local",
        (None, Some(_)) => "worktree",
        (None, None) if caller_in_worktree => "worktree",
        (None, None) => "local",
    };
    if environment == "local" && caller_in_worktree {
        return Err("Your thread runs in an isolated worktree, so created threads cannot use environment \"local\".".into());
    }
    let caller_mode = caller_shell["runtimeMode"]
        .as_str()
        .unwrap_or("approval-required");
    // An inherited default may need a stricter mode on a different provider; explicit
    // requests reach validation unchanged.
    let inherited = match context {
        CreationContext::HubWork {
            inherited_runtime_mode,
            ..
        } => inherited_runtime_mode.as_deref(),
        CreationContext::Session(_) | CreationContext::External(_) => None,
    };
    let inherited = inherited.map(|mode| {
        if auto_mode_unsupported(mode, &target) {
            "approval-required"
        } else {
            mode
        }
    });
    let runtime_mode = match (&external_policy, spec["runtimeMode"].as_str(), inherited) {
        (Some((_, mode)), _, _) => mode,
        (None, Some(mode), _) | (None, None, Some(mode)) => mode,
        (None, None, None) if caller_mode == "auto" => "approval-required",
        (None, None, None) => caller_mode,
    }
    .to_string();
    if external_policy.is_none() && privilege(&runtime_mode) > privilege(caller_mode) {
        return Err(format!("Your thread runs in \"{caller_mode}\" mode, so created threads cannot use higher-privileged \"{runtime_mode}\".").into());
    }
    if spec["enableComputerControl"] == true {
        let Some(client) = context.external() else {
            return Err("Threads cannot delegate computer control to tasks they create.".into());
        };
        client.assert_computer_control()?;
    }
    let title = spec["title"].as_str().map_or_else(
        || prompt_title_fallback(spec["prompt"].as_str().unwrap_or_default()),
        ToString::to_string,
    );
    let mut worktree_ref = None;
    let mut copy_changes_from = None;
    let mut planned_worktree_path = None;
    if environment == "worktree" {
        let base_ref = spec["baseRef"].as_str();
        let base_branch = spec["baseBranch"].as_str();
        if let (Some(r), Some(b)) = (base_ref, base_branch) {
            if r != b {
                return Err("baseRef and its deprecated baseBranch alias must match.".into());
            }
        }
        let requested = base_ref.or(base_branch).unwrap_or("HEAD").to_string();
        // Named refs are shared across linked worktrees while HEAD is checkout-local: a
        // same-project request resolves from the caller's own checkout.
        let source_cwd = if caller_project == project_id {
            caller_shell["worktreePath"]
                .as_str()
                .unwrap_or(&workspace_root)
                .to_string()
        } else {
            workspace_root.clone()
        };
        let resolved =
            resolve_worktree_ref(source_cwd.clone(), workspace_root.clone(), requested).await?;
        let head_cwd = source_cwd.clone();
        let source_head = tokio::task::spawn_blocking(move || {
            git_stdout(
                Path::new(&head_cwd),
                &["rev-parse", "--verify", "HEAD^{commit}"],
            )
        })
        .await
        .map_err(|e| e.to_string())??;
        copy_changes_from = (source_head == resolved).then_some(source_cwd);
        worktree_ref = Some(resolved);
        let path: PathBuf = state.config.worktrees_dir.join(stable_gateway_digest(
            &json!({ "operationId": operation_id, "index": index }),
            12,
        ));
        if path.exists() {
            return Err(format!(
                "Worktree path \"{}\" already exists. Saint will not reuse or remove a pre-existing path.",
                path.display()
            )
            .into());
        }
        planned_worktree_path = Some(path.to_string_lossy().to_string());
    }
    // Deterministic like the planned path, so an exact-plan retry resolves to the same branch.
    let new_branch = (environment == "worktree").then(|| {
        format!(
            "{WORKTREE_BRANCH_PREFIX}/{}",
            stable_gateway_digest(
                &json!({ "operationId": operation_id, "index": index, "resource": "worktree-branch" }),
                8,
            )
        )
    });
    Ok(Prepared {
        index,
        spec: spec.clone(),
        project_id,
        workspace_root,
        target,
        environment,
        runtime_mode,
        title,
        project_scripts: project["scripts"].clone(),
        worktree_ref,
        copy_changes_from,
        new_branch,
        planned_worktree_path,
        ids: agent_creation_ids(operation_id, index),
    })
}

/// The canonical stored plan (TypeScript `canonicalJson(prepared.map(...))`).
fn plan_json(prepared: &[Prepared]) -> String {
    let entries: Vec<Value> = prepared
        .iter()
        .map(|entry| {
            json!({
                "index": entry.index,
                "notifyCreatorOnComplete": entry.spec["notifyCreatorOnComplete"] == true,
                "projectId": entry.project_id,
                "workspaceRoot": entry.workspace_root,
                "environment": entry.environment,
                "runtimeMode": entry.runtime_mode,
                "worktreeRef": entry.worktree_ref,
                "newBranch": entry.new_branch,
                "plannedWorktreePath": entry.planned_worktree_path,
                "ownershipPreflightPassed": true,
                "ids": entry.ids,
            })
        })
        .collect();
    canonical_json(&Value::Array(entries))
}

/// TypeScript `recordCreatedWorktreeInPlan` and the repository's compare-and-set.
fn record_worktree_in_plan(
    state: &AppState,
    store: OperationStore,
    operation_id: &str,
    entry: &Prepared,
    created: &CreatedWorktree,
    proof: &OwnershipProof,
) -> Result<bool, ToolFailure> {
    let Some(operation) = db_read(state, |db| store.by_id(db, operation_id))? else {
        return Ok(false);
    };
    if operation.status != "dispatching" {
        return Ok(false);
    }
    let mut plan: Value = serde_json::from_str(&operation.plan_json)
        .map_err(|_| ToolFailure::Text("Stored gateway creation plan is not an array.".into()))?;
    let stored = plan
        .get_mut(entry.index)
        .ok_or_else(|| format!("Gateway creation plan has no entry {}.", entry.index))?;
    if stored["environment"] != "worktree"
        || stored["workspaceRoot"] != entry.workspace_root.as_str()
        || stored["plannedWorktreePath"].as_str() != Some(created.path.as_str())
        || stored["newBranch"].as_str() != created.branch.as_deref()
        || stored["ownershipPreflightPassed"] != true
    {
        return Err(format!(
            "Gateway creation plan entry {} does not match the created worktree.",
            entry.index
        )
        .into());
    }
    let mut ownership = json!({
        "operationId": operation_id,
        "path": created.path,
        "branch": created.branch,
        "token": proof.token,
        "gitDir": proof.git_dir,
        "head": proof.head,
        "recordedAt": now(),
    });
    if let Some(hash) = &proof.state_hash {
        ownership["stateHash"] = json!(hash);
    }
    stored["worktreeOwnership"] = ownership;
    let next = plan.to_string();
    db_write(state, |db| {
        store.replace_plan(db, operation_id, &operation.plan_json, &next)
    })
}

/// Creates one entry's worktree and records its ownership, then its thread and first turn.
async fn dispatch_entry(
    state: &Arc<AppState>,
    context: &CreationContext,
    operation_id: &str,
    entry: &Prepared,
    created_worktrees: &mut Vec<CreatedWorktree>,
    created_threads: &mut Vec<usize>,
) -> ToolResult {
    context.assert_authority(state)?;
    let mut branch = None;
    let mut worktree_path = None;
    let mut associated_ref = None;
    if entry.environment == "worktree" {
        let root = entry.workspace_root.clone();
        let path = entry.planned_worktree_path.clone().unwrap_or_default();
        let reference = entry.worktree_ref.clone().unwrap_or_default();
        let new_branch = entry.new_branch.clone();
        let copy_from = entry.copy_changes_from.clone();
        let created_path = path.clone();
        let resolved = tokio::task::spawn_blocking(move || {
            let resolved = crate::rpc::projects_and_git::create_detached_worktree_sync(
                Path::new(&root),
                &path,
                &reference,
                new_branch.as_deref(),
                copy_from.as_deref(),
                false,
                &HashMap::new(),
            )?;
            if let Some(source) = copy_from {
                crate::rpc::projects_and_git::copy_working_tree_changes(
                    Path::new(&source),
                    Path::new(&path),
                );
            }
            Ok::<_, String>(resolved)
        })
        .await
        .map_err(|e| e.to_string())?;
        // A worktree that appeared before a failure is still tracked for compensation.
        if Path::new(&created_path).exists() {
            created_worktrees.push(CreatedWorktree {
                cwd: entry.workspace_root.clone(),
                path: created_path.clone(),
                branch: entry.new_branch.clone(),
                proof: None,
            });
        }
        let resolved = resolved?;
        crate::rpc::features::automation_environment::run_setup_script(
            &entry.project_scripts,
            Path::new(&created_path),
        )
        .await
        .map_err(|e| format!("Worktree setup script failed: {e}"))?;
        let token = uuid::Uuid::new_v4().to_string();
        let record_path = created_path.clone();
        let record_branch = entry.new_branch.clone();
        let proof = tokio::task::spawn_blocking(move || {
            worktree_ownership::record(Path::new(&record_path), record_branch.as_deref(), &token)
        })
        .await
        .map_err(|e| e.to_string())??;
        let tracked = created_worktrees
            .last_mut()
            .filter(|w| w.path == created_path)
            .ok_or_else(|| ToolFailure::Text("The created worktree is not tracked.".into()))?;
        tracked.proof = Some(proof.clone());
        if !record_worktree_in_plan(state, context.store(), operation_id, entry, tracked, &proof)? {
            return Err(format!("Could not persist ownership for created worktree {created_path}; compensating it before dispatch.").into());
        }
        branch = entry.new_branch.clone();
        worktree_path = Some(created_path);
        associated_ref = Some(resolved);
    }

    let mode = interaction_mode(&entry.target);
    context.assert_authority(state)?;
    if context.external().is_none() {
        super::hub_work::assert_caller_may_create_thread_in_project(
            state,
            context.principal_id(),
            &entry.project_id,
        )?;
    }
    let thread_id = entry.id("threadId");
    let mut create = json!({
        "type": "thread.create",
        "commandId": entry.id("threadCreateCommandId"),
        "threadId": thread_id,
        "projectId": entry.project_id,
        "title": entry.title,
        "modelSelection": entry.target,
        "runtimeMode": entry.runtime_mode,
        "interactionMode": mode,
        "envMode": entry.environment,
        "branch": branch,
        "worktreePath": worktree_path,
        "creationSource": context.store().creation_source(),
        "gatewayOperationId": operation_id,
        "gatewayOperationIndex": entry.index,
        "createdAt": now(),
    });
    if context.external().is_none() {
        create["sourceThreadId"] = json!(context.principal_id());
    }
    if let Some(turn_id) = context.source_turn_id() {
        create["sourceTurnId"] = json!(turn_id);
    }
    if worktree_path.is_some() {
        create["associatedWorktreePath"] = json!(worktree_path);
        create["associatedWorktreeBranch"] = json!(branch);
        create["associatedWorktreeRef"] = json!(associated_ref);
    }
    dispatch(state, create).await?;
    created_threads.push(entry.index);

    context.assert_authority(state)?;
    let attachments = match context {
        CreationContext::Session(_) | CreationContext::External(_) => Vec::new(),
        CreationContext::HubWork { record, .. } => {
            let sources = record["sourceMessages"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let state = state.clone();
            let (thread, message) = (thread_id.clone(), entry.id("messageId"));
            let key = record["id"].as_str().unwrap_or_default().to_string();
            tokio::task::spawn_blocking(move || {
                super::delegated_attachments::clone_delegated_attachments(
                    &state, &sources, &thread, &message, &key,
                )
            })
            .await
            .map_err(|e| e.to_string())??
        }
    };
    context.assert_authority(state)?;
    let computer = entry.spec["enableComputerControl"] == true;
    dispatch(
        state,
        json!({
            "type": "thread.turn.start",
            "commandId": entry.id("turnStartCommandId"),
            "threadId": thread_id,
            "message": {
                "messageId": entry.id("messageId"),
                "role": "user",
                "text": entry.spec["prompt"],
                "attachments": attachments,
            },
            "modelSelection": entry.target,
            "dispatchMode": "queue",
            "dispatchOrigin": "agent",
            "runtimeMode": entry.runtime_mode,
            "interactionMode": mode,
            "computerControlMode": if computer { "request" } else { "off" },
            "createdAt": now(),
        }),
    )
    .await?;
    if context.external().is_some() {
        db_write(state, |db| {
            db.mark_external_mcp_task(operation_id, "created", &now())
        })?;
    }
    // The dispatch can outlive the caller turn; a child started in that window is compensated
    // with the rest of the operation.
    context.assert_authority(state)?;
    Ok(json!({
        "index": entry.index,
        "threadId": thread_id,
        "projectId": entry.project_id,
        "title": entry.title,
        "target": entry.target,
        "provider": entry.target["provider"],
        "model": entry.target["model"],
        "runtimeMode": entry.runtime_mode,
        "environment": entry.environment,
        "branch": branch,
        "worktreePath": worktree_path,
        "link": format!("thread://{thread_id}"),
        "status": "task_dispatched",
    }))
}

async fn dispatch(state: &Arc<AppState>, command: Value) -> Result<Value, ToolFailure> {
    crate::rpc::orchestration::dispatch_command(state.clone(), command)
        .await
        .map_err(|e| ToolFailure::Text(e.message))
}

/// Removes one compensated worktree: an unproven one only because this request just created
/// it, a proven one only while its proof still holds.
fn remove_worktree(worktree: &CreatedWorktree) -> Result<(), String> {
    let cwd = Path::new(&worktree.cwd);
    match &worktree.proof {
        None => {
            saint_git::git_remove_worktree(cwd, &worktree.path, true).map_err(|e| e.to_string())?;
            if let Some(branch) = &worktree.branch {
                // The operation's own saint/* branch: a non-forced delete fails whenever the
                // pinned ref is not merged, which would block exact-plan retries.
                git_stdout(cwd, &["branch", "-D", branch])?;
            }
        }
        Some(proof) => {
            if let Some(reason) = worktree_ownership::verify(Path::new(&worktree.path), proof)? {
                return Err(format!("Refusing live compensation: {reason}."));
            }
            saint_git::git_remove_worktree(cwd, &worktree.path, true).map_err(|e| e.to_string())?;
            if let Some(branch) = &worktree.branch {
                worktree_ownership::delete_branch_if_unchanged(cwd, branch, &proof.head)?;
            }
        }
    }
    Ok(())
}

/// TypeScript `compensateClaimedOperation`.
async fn compensate(
    state: &Arc<AppState>,
    store: OperationStore,
    operation_id: &str,
    prepared: &[Prepared],
    created_threads: &[usize],
    created_worktrees: Vec<CreatedWorktree>,
    failure: &ToolFailure,
) -> ToolFailure {
    if let Err(error) = db_write(state, |db| store.mark_compensating(db, operation_id)) {
        tracing::warn!(operation_id, error = %failure_text(&error), "agent gateway could not persist compensating status");
    }
    let mut errors: Vec<String> = Vec::new();
    let mut compensated_threads = 0;
    let mut compensated_worktrees = 0;
    for index in created_threads.iter().rev() {
        let entry = &prepared[*index];
        let thread_id = entry.id("threadId");
        match dispatch(
            state,
            json!({
                "type": "thread.delete",
                "commandId": entry.id("compensateCommandId"),
                "threadId": thread_id,
            }),
        )
        .await
        {
            Ok(_) => compensated_threads += 1,
            Err(error) => errors.push(format!("thread {thread_id}: {}", failure_text(&error))),
        }
    }
    for worktree in created_worktrees.into_iter().rev() {
        let path = worktree.path.clone();
        match tokio::task::spawn_blocking(move || remove_worktree(&worktree)).await {
            Ok(Ok(())) => compensated_worktrees += 1,
            Ok(Err(error)) => errors.push(format!("worktree {path}: {error}")),
            Err(error) => errors.push(format!("worktree {path}: {error}")),
        }
    }
    // Only now: until cleanup was tried, the task still holds one of the integration's places.
    if store == OperationStore::External {
        if let Err(error) = db_write(state, |db| {
            db.mark_external_mcp_task(operation_id, "failed", &now())
        }) {
            tracing::warn!(operation_id, error = %failure_text(&error), "agent gateway could not mark external task failed");
        }
    }
    let record = json!({
        "code": "dispatch_failed",
        "message": failure_text(failure),
        "createdThreadCount": created_threads.len(),
        "compensatedThreadCount": compensated_threads,
        "compensatedWorktreeCount": compensated_worktrees,
        "compensationErrors": errors,
    });
    let with_operation = |pending: bool| {
        let mut details = json!({ "operationId": operation_id });
        for (key, value) in record.as_object().into_iter().flatten() {
            details[key] = value.clone();
        }
        if pending {
            details["compensationPending"] = json!(true);
        }
        details
    };
    if !errors.is_empty() {
        if let Err(error) = db_write(state, |db| {
            store.record_compensation_failure(db, operation_id, &record.to_string())
        }) {
            tracing::warn!(operation_id, error = %failure_text(&error), "agent gateway compensation status could not be persisted");
        }
        tracing::warn!(operation_id, errors = ?errors, "agent gateway compensation remains pending");
        return GatewayError::new(
            "operation_failed",
            "Saint could not dispatch the exact creation plan and cleanup is still pending. The durable operation remains compensating and will never create replacements.",
            Some(with_operation(true)),
        )
        .into();
    }
    if let Err(status_error) = db_write(state, |db| {
        store.fail(db, operation_id, &record.to_string())
    }) {
        let mut details = with_operation(true);
        if let Some(list) = details["compensationErrors"].as_array_mut() {
            list.push(json!(format!(
                "operation status: {}",
                failure_text(&status_error)
            )));
        }
        if let Err(error) = db_write(state, |db| {
            store.record_compensation_failure(db, operation_id, &record.to_string())
        }) {
            tracing::warn!(operation_id, error = %failure_text(&error), "agent gateway fallback status could not be persisted");
        }
        return GatewayError::new(
            "operation_failed",
            "Saint compensated the created resources but could not persist a terminal operation status. The operation remains compensating and will never create replacements.",
            Some(details),
        )
        .into();
    }
    GatewayError::new(
        "operation_failed",
        "Saint could not dispatch the exact creation plan. Created operation-owned resources were compensated; no replacements were created.",
        Some(with_operation(false)),
    )
    .into()
}

/// TypeScript `appendThreadCreationRecap`: a transcript row in the caller's turn.
async fn append_recap(state: &Arc<AppState>, caller: &GatewayCaller, result: &Value) {
    let operation_id = result["operationId"].as_str().unwrap_or_default();
    let marker = stable_gateway_digest(
        &json!({ "operationId": operation_id, "kind": "threads-created-recap" }),
        32,
    );
    let count = result["createdCount"].as_u64().unwrap_or_default();
    let label = if count == 1 { "thread" } else { "threads" };
    let created_at = now();
    let command = json!({
        "type": "thread.activity.append",
        "commandId": format!("agent:{marker}:threads-created-recap"),
        "threadId": caller.thread_id,
        "activity": {
            "id": format!("gateway:{marker}:threads-created-recap"),
            "tone": "info",
            "kind": "saint.threads.created",
            "summary": format!("Created {count} Saint {label}"),
            "payload": {
                "source": "saint_mcp",
                "operationId": operation_id,
                "requestId": result["requestId"],
                "requestedCount": result["requestedCount"],
                "createdCount": result["createdCount"],
                "threads": result["threads"],
            },
            "turnId": caller.turn_id,
            "createdAt": created_at,
        },
        "createdAt": created_at,
    });
    if let Err(error) = dispatch(state, command).await {
        tracing::warn!(operation_id, caller_thread_id = %caller.thread_id, error = %failure_text(&error), "agent gateway could not append thread creation recap");
    }
}

/// TypeScript `operationStore.complete` with the Hub tracking that belongs to the same
/// transaction: a coordinator's threads become managed workers, and a Hub work item gets its
/// worker. A refused tracking step completes nothing, so the operation is compensated.
fn complete(
    state: &AppState,
    context: &CreationContext,
    operation_id: &str,
    request_id: &str,
    prepared: &[Prepared],
    result: &Value,
) -> Result<(), ToolFailure> {
    if context.external().is_some() {
        let completion = db_write(state, |db| {
            db.complete_external_mcp_operation(operation_id, &result.to_string(), &now())
        })?;
        return match completion {
            ExternalCompletion::Completed => Ok(()),
            ExternalCompletion::IntegrationInactive => {
                Err("External MCP integration became inactive before creation committed.".into())
            }
            ExternalCompletion::NotDispatching => {
                Err("External MCP operation was not dispatching at creation commit.".into())
            }
        };
    }
    let caller_thread_id = context.principal_id();
    let hub = super::hub_work::managed_worker_hub(state, caller_thread_id)?;
    let threads: Vec<(String, String, Option<String>)> = result["threads"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|thread| {
            let index = thread["index"].as_u64().unwrap_or_default() as usize;
            (
                thread["threadId"].as_str().unwrap_or_default().to_string(),
                thread["title"].as_str().unwrap_or_default().to_string(),
                prepared
                    .iter()
                    .find(|p| p.index == index)
                    .and_then(|p| p.spec["prompt"].as_str())
                    .map(ToString::to_string),
            )
        })
        .collect();
    let batch_id = match context {
        CreationContext::HubWork { batch_id, .. } => batch_id.clone(),
        CreationContext::Session(_) | CreationContext::External(_) => operation_id.to_string(),
    };
    let work_item = context.work_item_id().map(ToString::to_string);
    let now = now();
    let (events, attached) = db_write(state, |db| {
        db.complete_gateway_operation_with(operation_id, &result.to_string(), &now, |db| {
            let mut events = Vec::new();
            if let Some(project_id) = &hub {
                match db.record_managed_workers(
                    &saint_sqlite::repo_hub_work::ManagedWorkerBatch {
                        project_id,
                        coordinator_thread_id: caller_thread_id,
                        request_id,
                        batch_id: &batch_id,
                        threads: &threads,
                        now: &now,
                    },
                )? {
                    Ok(recorded) => events = recorded,
                    Err(message) => return Ok(Err(message)),
                }
            }
            let mut attached = None;
            if let (Some(work_item), Some((worker, _, _))) = (&work_item, threads.first()) {
                match super::hub_work::attach_worker_in(db, work_item, worker)? {
                    Ok(record) => attached = Some(record),
                    Err(message) => return Ok(Err(message)),
                }
            }
            Ok(Ok((events, attached)))
        })
    })?
    .map_err(ToolFailure::Text)?;
    super::hub_work::publish_project_events(state, events);
    if let Some(record) = attached {
        super::hub_work::notify_changed(state, &record);
    }
    if let Some(project_id) = &hub {
        crate::project_agent::schedule_digest(state, project_id);
    }
    Ok(())
}

/// TypeScript `run`.
async fn run(state: &Arc<AppState>, context: &CreationContext, input: Value) -> ToolResult {
    let principal_id = context.principal_id().to_string();
    let store = context.store();
    let request_id = input["requestId"].as_str().unwrap_or_default().to_string();
    let turn_id = context.caller_turn_id();
    if turn_id.is_none() && context.external().is_none() {
        return Err(GatewayError::new(
            "caller_turn_inactive",
            "Thread creation requires an active caller turn.",
            None,
        )
        .into());
    }
    let turn_scope = turn_id.clone().unwrap_or_default();
    let key = format!(
        "{principal_id}\u{0}{}",
        turn_id.as_deref().unwrap_or(&request_id)
    );
    with_plan_lock(key, async {
        // Host economy: an agent may not add threads while memory is critical or seats are full.
        // An unreadable host sample refuses nothing, as TypeScript before its first sample.
        if let CreationContext::Session(_) = context {
            if let Some(reason) = crate::rpc::server_and_provider::spawn_refusal(state)
                .await
                .ok()
                .flatten()
            {
                return Err(GatewayError::new("host_busy", reason, None).into());
            }
        }
        let specs = input["threads"].as_array().cloned().unwrap_or_default();
        if context.external().is_some() && specs.len() != 1 {
            return Err(GatewayError::new(
                "creation_limit_exceeded",
                "External MCP integrations may create exactly one task per request.",
                None,
            )
            .into());
        }
        let caller_shell = match context {
            CreationContext::External(_) => Value::Null,
            _ => require_thread_shell(state, &principal_id)?,
        };
        let mut scope = json!({
            "principalKind": context.principal_kind(),
            "principalId": principal_id,
            "requestId": request_id,
        });
        if let Some(turn_id) = &turn_id {
            scope["callerTurnId"] = json!(turn_id);
        }
        let operation_id = format!("gateway:create:{}", stable_gateway_digest(&scope, 32));
        // Hub routing metadata belongs to admission, not to the plan's retry identity.
        let mut identity = input.clone();
        for spec in identity["threads"].as_array_mut().into_iter().flatten() {
            if let Some(spec) = spec.as_object_mut() {
                spec.remove("taskKey");
                spec.remove("routingReason");
            }
        }
        let fingerprint = stable_gateway_digest(&identity, 64);

        let existing = db_read(state, |db| match store {
            OperationStore::Gateway => db.gateway_operation_by_scope(&principal_id, &turn_scope),
            OperationStore::External => {
                db.external_mcp_operation_by_request(&principal_id, &request_id)
            }
        })?;
        if let Some(existing) = existing {
            context.assert_authority(state)?;
            if matches!(context, CreationContext::Session(_)) && existing.request_id != request_id {
                return Err(plan_locked(&existing));
            }
            if existing.fingerprint != fingerprint {
                return Err(idempotency_conflict(&request_id, &existing.operation_id));
            }
            return match existing.status.as_str() {
                "completed" => Ok(stored_result(&existing)),
                "failed" => Err(operation_failed(&existing)),
                _ => await_replay(state, context, &existing.operation_id).await,
            };
        }
        if let CreationContext::Session(_) = context {
            super::hub_work::authorize_managed_goal_creation(state, &principal_id, specs.len())?;
        }
        if specs.iter().any(|spec| spec.get("branchName").is_some()) {
            return Err("\"branchName\" is no longer supported for managed worktrees. Saint creates a managed temporary branch and renames it after the first prompt; create additional branches inside the new thread if needed.".into());
        }
        let availabilities = super::target::load_provider_availabilities(state).await;
        let mut prepared = Vec::with_capacity(specs.len());
        for (index, spec) in specs.iter().enumerate() {
            prepared.push(
                prepare(
                    state,
                    context,
                    &caller_shell,
                    &operation_id,
                    &availabilities,
                    index,
                    spec,
                )
                .await?,
            );
        }
        let planned: Vec<&String> = prepared
            .iter()
            .filter_map(|p| p.planned_worktree_path.as_ref())
            .collect();
        let unique: std::collections::HashSet<&&String> = planned.iter().collect();
        if unique.len() != planned.len() {
            return Err("The creation plan resolves multiple entries to the same generated worktree path.".into());
        }
        context.assert_authority(state)?;

        let plan = plan_json(&prepared);
        let (reservation, operation) = match store {
            OperationStore::Gateway => db_write(state, |db| {
                db.reserve_gateway_operation(&NewGatewayOperation {
                    operation_id: &operation_id,
                    caller_thread_id: &principal_id,
                    caller_turn_id: &turn_scope,
                    request_id: &request_id,
                    fingerprint: &fingerprint,
                    requested_count: prepared.len() as i64,
                    plan_json: &plan,
                    now: &now(),
                })
            })?,
            OperationStore::External => {
                let reservation = db_write(state, |db| {
                    db.reserve_external_mcp_operation(&NewExternalOperation {
                        operation_id: &operation_id,
                        integration_id: &principal_id,
                        request_id: &request_id,
                        fingerprint: &fingerprint,
                        plan_json: &plan,
                        now: &now(),
                    })
                })?;
                match reservation {
                    ExternalReservation::Reserved(op) => (GatewayReservation::Reserved, op),
                    ExternalReservation::Replay(op) => (GatewayReservation::Replay, op),
                    ExternalReservation::IdempotencyConflict(op) => {
                        (GatewayReservation::IdempotencyConflict, op)
                    }
                    ExternalReservation::ConcurrencyLimited { active, limit } => {
                        return Err(GatewayError::new(
                            "concurrency_limited",
                            format!("This integration already has {active} active externally created tasks/operations (limit {limit})."),
                            None,
                        )
                        .into());
                    }
                    ExternalReservation::IntegrationInactive => {
                        return Err("External MCP integration is inactive.".into());
                    }
                }
            }
        };
        match reservation {
            GatewayReservation::IdempotencyConflict => {
                return Err(idempotency_conflict(&request_id, &operation.operation_id));
            }
            GatewayReservation::CreationPlanLocked => return Err(plan_locked(&operation)),
            GatewayReservation::Replay if operation.status == "completed" => {
                return Ok(stored_result(&operation));
            }
            GatewayReservation::Replay if operation.status == "failed" => {
                return Err(operation_failed(&operation));
            }
            GatewayReservation::Replay if operation.status != "reserved" => {
                return await_replay(state, context, &operation_id).await;
            }
            _ => {}
        }
        if !db_write(state, |db| store.mark_dispatching(db, &operation_id))? {
            return await_replay(state, context, &operation_id).await;
        }

        let mut created_worktrees = Vec::new();
        let mut created_threads = Vec::new();
        let mut results = Vec::with_capacity(prepared.len());
        // The integration owns its task before anything of it exists.
        let mut failure = match store {
            OperationStore::Gateway => None,
            OperationStore::External => db_write(state, |db| {
                let entry = &prepared[0];
                db.register_external_mcp_task(
                    &operation,
                    &entry.id("threadId"),
                    &entry.project_id,
                    &now(),
                )
            })
            .err(),
        };
        for entry in &prepared {
            if failure.is_some() {
                break;
            }
            match dispatch_entry(
                state,
                context,
                &operation_id,
                entry,
                &mut created_worktrees,
                &mut created_threads,
            )
            .await
            {
                Ok(result) => results.push(result),
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        let result = json!({
            "operationId": operation_id,
            "requestId": request_id,
            "requestedCount": specs.len(),
            "createdCount": results.len(),
            "threadIds": results.iter().map(|r| r["threadId"].clone()).collect::<Vec<_>>(),
            "threads": results,
        });
        if failure.is_none() {
            if let Err(error) =
                complete(state, context, &operation_id, &request_id, &prepared, &result)
            {
                failure = Some(error);
            }
        }
        if let Some(failure) = failure {
            return Err(compensate(
                state,
                store,
                &operation_id,
                &prepared,
                &created_threads,
                created_worktrees,
                &failure,
            )
            .await);
        }
        if let CreationContext::Session(caller) = context {
            append_recap(state, caller, &result).await;
        }
        Ok(result)
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// Startup recovery
// ---------------------------------------------------------------------------------------------

/// TypeScript `RecoverableCreationPlanEntry`.
struct RecoverableEntry {
    workspace_root: String,
    environment: String,
    new_branch: Option<String>,
    planned_worktree_path: Option<String>,
    ownership: Option<OwnershipProof>,
    thread_id: String,
    compensate_command_id: String,
}

/// TypeScript `redactCreationPlanForPurgedCaller`: what recovery of a purged caller's
/// in-flight operation still needs, without the caller's prompts or local workspace.
pub(crate) fn redact_plan_for_purged_caller(
    plan_json: &str,
    operation_id: &str,
) -> Result<String, String> {
    let entries = recoverable_plan(plan_json, operation_id)?;
    let raw: Vec<Value> = serde_json::from_str(plan_json).map_err(|e| e.to_string())?;
    let redacted: Vec<Value> = entries
        .iter()
        .zip(&raw)
        .map(|(entry, value)| {
            let mut out = serde_json::Map::new();
            let workspace_root = if entry.environment == "worktree" {
                entry.workspace_root.as_str()
            } else {
                ""
            };
            out.insert("workspaceRoot".into(), json!(workspace_root));
            out.insert("environment".into(), json!(entry.environment));
            if let Some(reference) = value["worktreeRef"].as_str().filter(|r| !r.is_empty()) {
                out.insert("worktreeRef".into(), json!(reference));
            }
            out.insert("newBranch".into(), json!(entry.new_branch));
            out.insert(
                "plannedWorktreePath".into(),
                json!(entry.planned_worktree_path),
            );
            out.insert(
                "ownershipPreflightPassed".into(),
                json!(value["ownershipPreflightPassed"] == true),
            );
            let owned = &value["worktreeOwnership"];
            let ownership = entry.ownership.as_ref().map(|proof| {
                let mut o = serde_json::Map::new();
                o.insert("operationId".into(), json!(operation_id));
                o.insert("path".into(), owned["path"].clone());
                o.insert("branch".into(), json!(proof.branch));
                o.insert("token".into(), json!(proof.token));
                o.insert("gitDir".into(), json!(proof.git_dir));
                o.insert("head".into(), json!(proof.head));
                if let Some(hash) = &proof.state_hash {
                    o.insert("stateHash".into(), json!(hash));
                }
                o.insert("recordedAt".into(), owned["recordedAt"].clone());
                Value::Object(o)
            });
            out.insert("worktreeOwnership".into(), ownership.unwrap_or(Value::Null));
            out.insert(
                "ids".into(),
                json!({
                    "threadId": entry.thread_id,
                    "compensateCommandId": entry.compensate_command_id,
                }),
            );
            Value::Object(out)
        })
        .collect();
    serde_json::to_string(&redacted).map_err(|e| e.to_string())
}

/// TypeScript `parseRecoverableCreationPlan`.
fn recoverable_plan(plan_json: &str, operation_id: &str) -> Result<Vec<RecoverableEntry>, String> {
    let plan: Value = serde_json::from_str(plan_json).map_err(|e| e.to_string())?;
    let entries = plan
        .as_array()
        .ok_or("Stored gateway creation plan is not an array.")?;
    entries
        .iter()
        .enumerate()
        .map(|(index, value)| {
            if !value.is_object() {
                return Err(format!(
                    "Stored gateway creation plan entry {index} is invalid."
                ));
            }
            let ids = &value["ids"];
            if !ids.is_object() {
                return Err(format!(
                    "Stored gateway creation plan entry {index} has no deterministic ids."
                ));
            }
            let nullable_text = |v: &Value| v.is_null() || v.is_string();
            if !value["workspaceRoot"].is_string()
                || !matches!(value["environment"].as_str(), Some("local" | "worktree"))
                || !nullable_text(&value["worktreeRef"])
                || !nullable_text(&value["newBranch"])
                || !nullable_text(&value["plannedWorktreePath"])
                || !ids["threadId"].is_string()
                || !ids["compensateCommandId"].is_string()
            {
                return Err(format!(
                    "Stored gateway creation plan entry {index} is incomplete."
                ));
            }
            let owned = &value["worktreeOwnership"];
            let ownership = (owned["operationId"] == operation_id
                && owned["path"].is_string()
                && nullable_text(&owned["branch"])
                && owned["token"].is_string()
                && owned["gitDir"].is_string()
                && owned["head"].is_string()
                && (owned.get("stateHash").is_none() || owned["stateHash"].is_string())
                && owned["recordedAt"].is_string()
                && owned["path"] == value["plannedWorktreePath"]
                && owned["branch"] == value["newBranch"])
                .then(|| OwnershipProof {
                    token: owned["token"].as_str().unwrap_or_default().to_string(),
                    git_dir: owned["gitDir"].as_str().unwrap_or_default().to_string(),
                    branch: owned["branch"].as_str().map(ToString::to_string),
                    head: owned["head"].as_str().unwrap_or_default().to_string(),
                    state_hash: owned["stateHash"].as_str().map(ToString::to_string),
                });
            let text = |v: &Value| v.as_str().map(ToString::to_string);
            Ok(RecoverableEntry {
                workspace_root: text(&value["workspaceRoot"]).unwrap_or_default(),
                environment: text(&value["environment"]).unwrap_or_default(),
                new_branch: text(&value["newBranch"]),
                planned_worktree_path: text(&value["plannedWorktreePath"]),
                ownership,
                thread_id: text(&ids["threadId"]).unwrap_or_default(),
                compensate_command_id: text(&ids["compensateCommandId"]).unwrap_or_default(),
            })
        })
        .collect()
}

/// Startup cleanup of one interrupted entry's worktree (TypeScript `startupRecovery.ts`).
fn recover_worktree(entry: &RecoverableEntry) -> Result<(), String> {
    let Some(path) = entry.planned_worktree_path.as_deref() else {
        return Ok(());
    };
    let root = Path::new(&entry.workspace_root);
    let branch = match &entry.new_branch {
        Some(name) => saint_git::git_list_branches_detailed(root)
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|b| !b.is_remote && &b.name == name),
        None => None,
    };
    let Some(proof) = &entry.ownership else {
        if Path::new(path).exists() || branch.is_some() {
            return Err(format!("Cleanup remains pending for unverified worktree plan {path}; automatic removal is unsafe without a durable ownership marker."));
        }
        return Ok(());
    };
    if !Path::new(path).exists() {
        if branch.is_some() {
            return Err(format!(
                "Refusing to delete branch {}: the owned worktree is missing, so current branch ownership cannot be verified.",
                entry.new_branch.as_deref().unwrap_or_default()
            ));
        }
        return Ok(());
    }
    if entry.new_branch.is_some()
        && branch.as_ref().and_then(|b| b.worktree_path.as_deref()) != Some(path)
    {
        return Err(format!("Refusing to clean worktree {path}: git does not register the operation-owned branch at that path."));
    }
    if let Some(reason) = worktree_ownership::verify(Path::new(path), proof)? {
        return Err(format!("Refusing to clean worktree {path}: {reason}."));
    }
    saint_git::git_remove_worktree(root, path, true).map_err(|e| e.to_string())?;
    if let Some(branch) = &entry.new_branch {
        worktree_ownership::delete_branch_if_unchanged(root, branch, &proof.head)?;
    }
    Ok(())
}

/// One interrupted operation: fails a reserved plan, otherwise compensates what it created.
async fn recover_operation(
    state: &Arc<AppState>,
    store: OperationStore,
    operation: &GatewayOperationRow,
) -> Result<(), String> {
    let text = |f: ToolFailure| failure_text(&f);
    let operation_id = operation.operation_id.as_str();
    if operation.status == "reserved" {
        let error = json!({
            "code": "server_restarted_before_dispatch",
            "message": "Saint restarted before dispatch began. No git or orchestration resources were touched.",
        });
        return db_write(state, |db| store.fail(db, operation_id, &error.to_string()))
            .map_err(text);
    }
    db_write(state, |db| store.mark_compensating(db, operation_id)).map_err(text)?;
    let plan = recoverable_plan(&operation.plan_json, operation_id)?;
    let mut errors = Vec::new();
    for entry in plan.iter().rev() {
        let outcome: Result<(), String> = async {
            let shell = db_read(state, |db| db.get_thread_shell_json(&entry.thread_id)).map_err(text)?;
            if let Some(shell) = shell {
                if shell["creationSource"] != store.creation_source() || shell["gatewayOperationId"] != operation_id {
                    return Err(format!(
                        "Refusing to delete thread {}: gateway ownership does not match operation {operation_id}.",
                        entry.thread_id
                    ));
                }
                dispatch(
                    state,
                    json!({
                        "type": "thread.delete",
                        "commandId": entry.compensate_command_id,
                        "threadId": entry.thread_id,
                    }),
                )
                .await
                .map_err(text)?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = outcome {
            errors.push(error);
        }
    }
    let plan = Arc::new(plan);
    for index in (0..plan.len()).rev() {
        if plan[index].environment != "worktree" {
            continue;
        }
        let plan = plan.clone();
        match tokio::task::spawn_blocking(move || recover_worktree(&plan[index])).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => errors.push(error),
            Err(error) => errors.push(error.to_string()),
        }
    }
    if !errors.is_empty() {
        let error = json!({
            "code": "recovery_compensation_failed",
            "message": "Saint could not fully compensate the interrupted operation during startup recovery. The sanitized operation remains retryable and some resources may require manual cleanup; no replacements will be created.",
            "errors": errors,
        });
        db_write(state, |db| {
            store.record_compensation_failure(db, operation_id, &error.to_string())
        })
        .map_err(text)?;
        tracing::warn!(operation_id, errors = ?errors, "agent gateway recovery remains incomplete");
        return Ok(());
    }
    let error = json!({
        "code": "server_restarted",
        "message": "Saint restarted before the operation completed. Deterministic operation-owned resources were compensated; no replacements were created.",
        "compensatedCount": plan.len(),
    });
    db_write(state, |db| store.fail(db, operation_id, &error.to_string())).map_err(text)
}

/// TypeScript `recoverInterruptedAgentGatewayOperations`: settles every creation a restart
/// interrupted, one at a time.
pub(crate) async fn recover_interrupted_operations(state: &Arc<AppState>) {
    for store in [OperationStore::Gateway, OperationStore::External] {
        recover_interrupted_in(state, store).await;
    }
}

async fn recover_interrupted_in(state: &Arc<AppState>, store: OperationStore) {
    let operations = match db_read(state, |db| store.list_non_terminal(db)) {
        Ok(operations) => operations,
        Err(error) => {
            tracing::warn!(error = %failure_text(&error), "agent gateway recovery could not list interrupted operations");
            return;
        }
    };
    for operation in &operations {
        if let Err(detail) = recover_operation(state, store, operation).await {
            let error = json!({
                "code": "startup_recovery_failed",
                "message": "Saint could not recover the interrupted operation. The sanitized operation remains retryable and resources may require manual cleanup; no replacements will be created.",
                "error": detail,
            });
            if let Err(persist) = db_write(state, |db| {
                store.record_compensation_failure(db, &operation.operation_id, &error.to_string())
            }) {
                tracing::warn!(operation_id = %operation.operation_id, error = %failure_text(&persist), "agent gateway recovery status could not be persisted");
            }
            tracing::warn!(operation_id = %operation.operation_id, error = %detail, "agent gateway recovery failed");
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::agent_gateway::flow_tools::tests::{body_of, call_as, running};
    use crate::agent_gateway::target::tests::seed_statuses;

    fn git(cwd: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    pub(in crate::agent_gateway) fn repo(root: &Path) {
        std::fs::create_dir_all(root).unwrap();
        git(root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "a").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "init"]);
    }

    pub(in crate::agent_gateway) fn project(
        state: &AppState,
        id: &str,
        root: &Path,
        scripts: &str,
    ) {
        let now = crate::rpc::features::now_iso();
        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .upsert_project(
                id,
                "project",
                id,
                root.to_str().unwrap(),
                None,
                scripts,
                false,
                None,
                &now,
                &now,
            )
            .unwrap();
    }

    fn shell(state: &AppState, id: &str) -> Option<Value> {
        db_read(state, |db| db.get_thread_shell_json(id)).unwrap()
    }

    fn error_of(result: &Value) -> Value {
        assert_eq!(result["isError"], true, "{result}");
        serde_json::from_str::<Value>(result["content"][0]["text"].as_str().unwrap())
            .map(|v| v["error"].clone())
            .unwrap_or_else(|_| result["content"][0]["text"].clone())
    }

    pub(in crate::agent_gateway) fn agy() -> Value {
        json!({ "provider": "antigravity", "model": "Gemini 3.1 Pro", "options": { "reasoningEffort": "high" } })
    }

    #[tokio::test]
    async fn an_agent_creates_replays_and_compensates_threads() {
        let (state, tmp) = crate::rpc::features::tests::test_state();
        let root = tmp.join("repo");
        repo(&root);
        project(&state, "p-1", &root, "[]");
        seed_statuses(&state);
        running(&state, "t-1", "t-1:turn");

        let args = json!({
            "requestId": "req-1",
            "threads": [
                { "prompt": "Write the docs", "target": agy() },
                { "prompt": "Fix tests", "title": "Tests", "target": agy(), "environment": "worktree" },
            ],
        });
        let created = body_of(&call_as(&state, "t-1", "saint_create_threads", args.clone()).await);
        assert_eq!(created["requestedCount"], 2);
        assert_eq!(created["createdCount"], 2);
        let operation_id = created["operationId"].as_str().unwrap().to_string();
        assert!(operation_id.starts_with("gateway:create:"));
        let local = &created["threads"][0];
        assert_eq!(local["title"], "Write the docs");
        assert_eq!(local["environment"], "local");
        assert_eq!(local["status"], "task_dispatched");
        assert_eq!(local["runtimeMode"], "approval-required");
        assert_eq!(
            local["link"],
            format!("thread://{}", local["threadId"].as_str().unwrap())
        );
        let isolated = &created["threads"][1];
        let path = isolated["worktreePath"].as_str().unwrap();
        assert!(Path::new(path).join("a.txt").exists());
        assert!(path.starts_with(state.config.worktrees_dir.to_str().unwrap()));
        assert!(isolated["branch"].as_str().unwrap().starts_with("saint/"));
        let child = shell(&state, isolated["threadId"].as_str().unwrap()).unwrap();
        assert_eq!(child["creationSource"], "saint_mcp");
        assert_eq!(child["sourceThreadId"], "t-1");
        assert_eq!(child["gatewayOperationId"], operation_id.as_str());
        assert_eq!(child["gatewayOperationIndex"], 1);
        assert_eq!(child["envMode"], "worktree");
        let operation = db_read(&state, |db| db.gateway_operation_by_id(&operation_id))
            .unwrap()
            .unwrap();
        assert_eq!(operation.status, "completed");
        let plan: Value = serde_json::from_str(&operation.plan_json).unwrap();
        assert_eq!(plan[1]["worktreeOwnership"]["path"], path);

        // The same request replays; another plan in the same turn is refused.
        let replay = body_of(&call_as(&state, "t-1", "saint_create_threads", args.clone()).await);
        assert_eq!(replay, created);
        let locked = error_of(
            &call_as(
                &state,
                "t-1",
                "saint_create_threads",
                json!({ "requestId": "req-2", "threads": [{ "prompt": "x", "target": agy() }] }),
            )
            .await,
        );
        assert_eq!(locked["code"], "creation_plan_locked");
        assert_eq!(locked["details"]["requestId"], "req-1");
        let conflict = error_of(
            &call_as(
                &state,
                "t-1",
                "saint_create_threads",
                json!({ "requestId": "req-1", "threads": [{ "prompt": "other", "target": agy() }] }),
            )
            .await,
        );
        assert_eq!(conflict["code"], "idempotency_conflict");

        // A setup script that fails after the first thread exists undoes the whole plan.
        let broken = tmp.join("broken");
        repo(&broken);
        project(
            &state,
            "p-2",
            &broken,
            r#"[{"id":"s","name":"Setup","command":"exit 3","runOnWorktreeCreate":true}]"#,
        );
        running(&state, "t-2", "t-2:turn");
        let failed = error_of(
            &call_as(
                &state,
                "t-2",
                "saint_create_threads",
                json!({
                    "requestId": "req-3",
                    "threads": [
                        { "prompt": "first", "target": agy() },
                        { "prompt": "second", "target": agy(), "projectId": "p-2", "environment": "worktree" },
                    ],
                }),
            )
            .await,
        );
        assert_eq!(failed["code"], "operation_failed", "{failed}");
        let details = &failed["details"];
        assert_eq!(details["createdThreadCount"], 1);
        assert_eq!(details["compensatedThreadCount"], 1);
        assert_eq!(details["compensatedWorktreeCount"], 1);
        assert!(details["message"]
            .as_str()
            .unwrap()
            .starts_with("Worktree setup script failed"));
        let ids = agent_creation_ids(details["operationId"].as_str().unwrap(), 0);
        assert!(shell(&state, ids["threadId"].as_str().unwrap()).is_none());
        let branches = saint_git::git_list_branches(&broken).unwrap();
        assert!(
            branches.iter().all(|b| !b.name.starts_with("saint/")),
            "{branches:?}"
        );
        let failed_op = db_read(&state, |db| {
            db.gateway_operation_by_id(details["operationId"].as_str().unwrap())
        })
        .unwrap()
        .unwrap();
        assert_eq!(failed_op.status, "failed");

        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn the_single_form_returns_its_thread_and_inputs_are_checked() {
        let (state, tmp) = crate::rpc::features::tests::test_state();
        let root = tmp.join("repo");
        repo(&root);
        project(&state, "p-1", &root, "[]");
        seed_statuses(&state);
        running(&state, "t-1", "t-1:turn");
        let single = body_of(
            &call_as(
                &state,
                "t-1",
                "saint_create_thread",
                json!({ "requestId": "one", "prompt": "Solo task", "provider": "antigravity", "model": "Gemini 3.1 Pro", "options": { "reasoningEffort": "low" } }),
            )
            .await,
        );
        assert_eq!(single["requestId"], "one");
        assert_eq!(single["index"], 0);
        assert_eq!(single["title"], "Solo task");
        assert!(single["operationId"].as_str().is_some());
        let effort = |thread: &Value| {
            let shell = shell(&state, thread["threadId"].as_str().unwrap()).unwrap();
            shell["modelSelection"]["options"]["reasoningEffort"].clone()
        };
        assert_eq!(effort(&single), "low");
        // Without an effort, Saint matches it to the task.
        running(&state, "t-9", "t-9:turn");
        let open = json!({ "requestId": "open", "prompt": "Solo", "provider": "antigravity", "model": "Gemini 3.1 Pro" });
        let open = body_of(&call_as(&state, "t-9", "saint_create_thread", open).await);
        assert_eq!(effort(&open), "auto");
        assert!(single.get("threads").is_none());

        running(&state, "t-2", "t-2:turn");
        let invalid = call_as(
            &state,
            "t-2",
            "saint_create_threads",
            json!({ "requestId": "r", "threads": [] }),
        )
        .await;
        assert_eq!(
            invalid["content"][0]["text"],
            "Invalid Saint creation plan: Expected a value with a length of at least 1, got []\n  at [\"threads\"]"
        );
        let escalated = call_as(
            &state,
            "t-2",
            "saint_create_threads",
            json!({ "requestId": "r", "threads": [{ "prompt": "x", "target": agy(), "runtimeMode": "full-access" }] }),
        )
        .await;
        assert_eq!(
            escalated["content"][0]["text"],
            "Your thread runs in \"approval-required\" mode, so created threads cannot use higher-privileged \"full-access\"."
        );
        let branch = call_as(
            &state,
            "t-2",
            "saint_create_threads",
            json!({ "requestId": "r", "threads": [{ "prompt": "x", "target": agy(), "branchName": "b" }] }),
        )
        .await;
        assert!(branch["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("\"branchName\" is no longer supported"));
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn a_restart_settles_interrupted_operations() {
        let (state, tmp) = crate::rpc::features::tests::test_state();
        let reserve = |id: &str, turn: &str| {
            db_write(&state, |db| {
                db.reserve_gateway_operation(&NewGatewayOperation {
                    operation_id: id,
                    caller_thread_id: "t-1",
                    caller_turn_id: turn,
                    request_id: "r",
                    fingerprint: "f",
                    requested_count: 1,
                    plan_json: r#"[{"environment":"local","ids":{"compensateCommandId":"c","threadId":"agent-missing"},"newBranch":null,"plannedWorktreePath":null,"workspaceRoot":"/w"}]"#,
                    now: "2026-01-01T00:00:00.000Z",
                })
            })
            .unwrap();
        };
        reserve("op-reserved", "turn-a");
        reserve("op-dispatching", "turn-b");
        db_write(&state, |db| {
            db.mark_gateway_operation_dispatching("op-dispatching", "n")
        })
        .unwrap();
        recover_interrupted_operations(&state).await;
        let error = |id: &str| {
            let row = db_read(&state, |db| db.gateway_operation_by_id(id))
                .unwrap()
                .unwrap();
            assert_eq!(row.status, "failed");
            serde_json::from_str::<Value>(row.error_json.as_deref().unwrap()).unwrap()["code"]
                .clone()
        };
        assert_eq!(error("op-reserved"), "server_restarted_before_dispatch");
        assert_eq!(error("op-dispatching"), "server_restarted");
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn pull_request_selectors_follow_typescript() {
        assert_eq!(pull_request_selector("#12"), Some((12, None)));
        assert_eq!(pull_request_selector(" #0 "), None);
        assert_eq!(
            pull_request_selector("https://github.com/a/b/pull/7/files"),
            Some((7, Some("a/b".into())))
        );
        assert_eq!(pull_request_selector("main"), None);
        assert_eq!(pull_request_selector("#x"), None);
    }

    #[test]
    fn a_purged_callers_plan_keeps_only_recovery_fields() {
        let plan = json!([
            {
                "workspaceRoot": "/repo",
                "environment": "local",
                "worktreeRef": null,
                "newBranch": null,
                "plannedWorktreePath": null,
                "prompt": "secret",
                "ids": {"threadId": "c-1", "compensateCommandId": "k-1", "messageId": "m"}
            },
            {
                "workspaceRoot": "/repo",
                "environment": "worktree",
                "worktreeRef": "main",
                "newBranch": "saint/x",
                "plannedWorktreePath": "/wt/x",
                "ownershipPreflightPassed": true,
                "worktreeOwnership": {
                    "operationId": "op", "path": "/wt/x", "branch": "saint/x", "token": "t",
                    "gitDir": "/repo/.git", "head": "abc", "recordedAt": "2026-01-01"
                },
                "ids": {"threadId": "c-2", "compensateCommandId": "k-2"}
            }
        ])
        .to_string();
        let redacted: Value =
            serde_json::from_str(&redact_plan_for_purged_caller(&plan, "op").unwrap()).unwrap();
        assert_eq!(redacted[0]["workspaceRoot"], "");
        assert!(redacted[0].get("prompt").is_none());
        assert!(redacted[0].get("worktreeRef").is_none());
        assert_eq!(redacted[0]["ownershipPreflightPassed"], false);
        assert_eq!(
            redacted[0]["ids"],
            json!({"threadId": "c-1", "compensateCommandId": "k-1"})
        );
        assert_eq!(redacted[1]["workspaceRoot"], "/repo");
        assert_eq!(redacted[1]["worktreeRef"], "main");
        assert_eq!(redacted[1]["worktreeOwnership"]["operationId"], "op");
        assert_eq!(redacted[1]["worktreeOwnership"]["recordedAt"], "2026-01-01");
        assert!(redact_plan_for_purged_caller("{}", "op").is_err());
    }
}
