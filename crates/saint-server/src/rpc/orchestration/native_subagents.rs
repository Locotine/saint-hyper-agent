//! Provider-native subagent threads: a subagent the provider runs inside a turn (a Codex
//! collab/sub-agent conversation, a Claude `Task`/`Agent` call) gets its own child thread
//! `subagent:<parentThreadId>:<providerThreadId>`, and the subagent's messages and activity are
//! written there instead of into the parent's transcript.
//!
//! Port of the TypeScript server's `ensureSubagentThread` (ProviderRuntimeIngestion.ts), the
//! identity decoders in `@saint/shared/subagents`, the Codex child-conversation routing of
//! `codexAppServerManager.ts`, and the Claude `parent_tool_use_id` routing of ClaudeAdapter.ts.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};
use uuid::Uuid;

use super::{
    apply_thread_create, apply_thread_meta_update, emit_domain_event, emit_shell_thread_upserted,
    existing_thread_session_meta, record_command_receipt, settle_thread_session,
};
use crate::provider_runtime::{
    AssistantSegment, ReasoningActivity, ReasoningTracker, SealedSegment,
};
use crate::AppState;

/// Most provider-native children one parent turn materializes; later ones keep running in the
/// provider but are not shown.
pub(crate) const MAX_NATIVE_CHILDREN_PER_PARENT_TURN: usize = 20;
const SUBAGENT_PROMPT_TITLE_MAX_CHARS: usize = 60;
pub(crate) const NATIVE_CHILD_CREATION_SOURCE: &str = "provider_native";

fn now_iso_millis() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

// ---------------------------------------------------------------------------
// Identity decoding (`@saint/shared/subagents`)
// ---------------------------------------------------------------------------

/// What a provider payload says about one subagent.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SubagentIdentity {
    pub provider_thread_id: Option<String>,
    pub agent_id: Option<String>,
    pub nickname: Option<String>,
    pub role: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub background: Option<bool>,
    pub prompt: Option<String>,
    pub status: Option<String>,
    pub message: Option<String>,
    pub model_is_requested_hint: Option<bool>,
}

impl SubagentIdentity {
    fn names_anyone(&self) -> bool {
        self.provider_thread_id.is_some()
            || self.agent_id.is_some()
            || self.nickname.is_some()
            || self.role.is_some()
    }

    fn dedupe_key(&self) -> String {
        let flag = |v: Option<bool>| if v == Some(true) { "1" } else { "0" };
        [
            self.provider_thread_id.as_deref().unwrap_or(""),
            self.agent_id.as_deref().unwrap_or(""),
            self.nickname.as_deref().unwrap_or(""),
            self.role.as_deref().unwrap_or(""),
            self.model.as_deref().unwrap_or(""),
            self.effort.as_deref().unwrap_or(""),
            flag(self.background),
            self.prompt.as_deref().unwrap_or(""),
            self.status.as_deref().unwrap_or(""),
            self.message.as_deref().unwrap_or(""),
            flag(self.model_is_requested_hint),
        ]
        .join("\u{1}")
    }
}

fn trimmed(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn record(value: Option<&Value>) -> Option<&Value> {
    value.filter(|v| v.is_object())
}

fn first_string(object: Option<&Value>, keys: &[&str]) -> Option<String> {
    let object = object?.as_object()?;
    keys.iter().find_map(|key| trimmed(object.get(*key)))
}

/// Internal agent definitions that only carry effort (`worker-<tier>`) are never a role.
pub(crate) fn is_worker_tier_subagent_role(role: &str) -> bool {
    let role = role.trim().to_ascii_lowercase();
    matches!(
        role.as_str(),
        "worker-low" | "worker-medium" | "worker-high" | "worker-xhigh"
    )
}

fn sanitize_role(role: Option<String>) -> Option<String> {
    role.filter(|r| !is_worker_tier_subagent_role(r))
}

fn source_identity(item: &Value) -> Option<SubagentIdentity> {
    let source = record(item.get("source"));
    let subagent = record(source.and_then(|s| s.get("subAgent")))
        .or_else(|| record(source.and_then(|s| s.get("sub_agent"))))
        .or_else(|| record(item.get("subAgent")));
    let thread_spawn = record(subagent.and_then(|s| s.get("thread_spawn")))
        .or_else(|| record(subagent.and_then(|s| s.get("threadSpawn"))));
    let identity = SubagentIdentity {
        provider_thread_id: first_string(
            Some(item),
            &[
                "threadId",
                "thread_id",
                "conversationId",
                "conversation_id",
                "receiverThreadId",
                "receiver_thread_id",
            ],
        )
        .or_else(|| first_string(thread_spawn, &["threadId", "thread_id"])),
        agent_id: first_string(Some(item), &["agentId", "agent_id", "id"])
            .or_else(|| first_string(thread_spawn, &["agentId", "agent_id", "id"]))
            .or_else(|| first_string(subagent, &["agentId", "agent_id", "id"])),
        nickname: first_string(Some(item), &["agentNickname", "agent_nickname", "nickname"])
            .or_else(|| {
                first_string(
                    thread_spawn,
                    &["agentNickname", "agent_nickname", "nickname", "name"],
                )
            })
            .or_else(|| {
                first_string(
                    subagent,
                    &["agentNickname", "agent_nickname", "nickname", "name"],
                )
            }),
        role: sanitize_role(
            first_string(
                Some(item),
                &["agentRole", "agent_role", "agentType", "agent_type"],
            )
            .or_else(|| {
                first_string(
                    thread_spawn,
                    &["agentRole", "agent_role", "agentType", "agent_type"],
                )
            })
            .or_else(|| {
                first_string(
                    subagent,
                    &["agentRole", "agent_role", "agentType", "agent_type"],
                )
            }),
        ),
        ..SubagentIdentity::default()
    };
    identity.names_anyone().then_some(identity)
}

pub(crate) fn decode_receiver_thread_ids(item: &Value) -> Vec<String> {
    for key in [
        "receiverThreadIds",
        "receiver_thread_ids",
        "threadIds",
        "thread_ids",
    ] {
        let Some(values) = item.get(key).and_then(Value::as_array) else {
            continue;
        };
        let ids: Vec<String> = values.iter().filter_map(|v| trimmed(Some(v))).collect();
        if !ids.is_empty() {
            return ids;
        }
    }
    first_string(
        Some(item),
        &[
            "receiverThreadId",
            "receiver_thread_id",
            "threadId",
            "thread_id",
            "newThreadId",
            "new_thread_id",
        ],
    )
    .into_iter()
    .collect()
}

fn decode_receiver_agents(item: &Value, fallback_thread_ids: &[String]) -> Vec<SubagentIdentity> {
    let top_model = first_string(
        Some(item),
        &[
            "model",
            "modelName",
            "model_name",
            "requestedModel",
            "requested_model",
        ],
    );
    let top_effort = first_string(
        Some(item),
        &["effort", "reasoningEffort", "reasoning_effort"],
    );
    let top_prompt = first_string(Some(item), &["prompt", "task", "message"]);
    let item_background = item.get("background").and_then(Value::as_bool) == Some(true);
    let agents = item
        .get("receiverAgents")
        .or_else(|| item.get("receiver_agents"))
        .or_else(|| item.get("agents"))
        .and_then(Value::as_array);
    let decoded: Vec<SubagentIdentity> = agents
        .map(|agents| {
            agents
                .iter()
                .enumerate()
                .filter_map(|(index, entry)| {
                    let object = record(Some(entry))?;
                    let provider_thread_id = first_string(
                        Some(object),
                        &[
                            "threadId",
                            "thread_id",
                            "receiverThreadId",
                            "receiver_thread_id",
                            "newThreadId",
                            "new_thread_id",
                        ],
                    )
                    .or_else(|| fallback_thread_ids.get(index).cloned())?;
                    let direct_model =
                        first_string(Some(object), &["model", "modelName", "model_name"]);
                    let requested_model =
                        first_string(Some(object), &["requestedModel", "requested_model"]);
                    let model = direct_model
                        .clone()
                        .or(requested_model)
                        .or_else(|| top_model.clone());
                    let background = object.get("background").and_then(Value::as_bool)
                        == Some(true)
                        || item_background;
                    Some(SubagentIdentity {
                        provider_thread_id: Some(provider_thread_id),
                        agent_id: first_string(
                            Some(object),
                            &[
                                "agentId",
                                "agent_id",
                                "receiverAgentId",
                                "receiver_agent_id",
                                "newAgentId",
                                "new_agent_id",
                                "id",
                            ],
                        ),
                        nickname: first_string(
                            Some(object),
                            &[
                                "agentNickname",
                                "agent_nickname",
                                "receiverAgentNickname",
                                "receiver_agent_nickname",
                                "newAgentNickname",
                                "new_agent_nickname",
                                "nickname",
                                "name",
                            ],
                        ),
                        role: sanitize_role(first_string(
                            Some(object),
                            &[
                                "agentRole",
                                "agent_role",
                                "receiverAgentRole",
                                "receiver_agent_role",
                                "newAgentRole",
                                "new_agent_role",
                                "agentType",
                                "agent_type",
                            ],
                        )),
                        model_is_requested_hint: (model.is_some() && direct_model.is_none())
                            .then_some(true),
                        model,
                        effort: first_string(
                            Some(object),
                            &["effort", "reasoningEffort", "reasoning_effort"],
                        )
                        .or_else(|| top_effort.clone()),
                        background: background.then_some(true),
                        prompt: first_string(Some(object), &["prompt", "task", "message"])
                            .or_else(|| top_prompt.clone()),
                        ..SubagentIdentity::default()
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    if !decoded.is_empty() {
        return decoded;
    }
    let Some(provider_thread_id) = fallback_thread_ids.first().cloned() else {
        return Vec::new();
    };
    vec![SubagentIdentity {
        provider_thread_id: Some(provider_thread_id),
        agent_id: first_string(
            Some(item),
            &["newAgentId", "new_agent_id", "agentId", "agent_id"],
        ),
        nickname: first_string(
            Some(item),
            &[
                "newAgentNickname",
                "new_agent_nickname",
                "agentNickname",
                "agent_nickname",
                "receiverAgentNickname",
                "receiver_agent_nickname",
            ],
        ),
        role: sanitize_role(first_string(
            Some(item),
            &[
                "receiverAgentRole",
                "receiver_agent_role",
                "newAgentRole",
                "new_agent_role",
                "agentRole",
                "agent_role",
                "agentType",
                "agent_type",
            ],
        )),
        model_is_requested_hint: top_model.is_some().then_some(true),
        model: top_model,
        effort: top_effort,
        background: item_background.then_some(true),
        prompt: top_prompt,
        ..SubagentIdentity::default()
    }]
}

fn agent_state(thread_id: String, object: Option<&Value>) -> SubagentIdentity {
    SubagentIdentity {
        provider_thread_id: Some(thread_id),
        agent_id: first_string(object, &["agentId", "agent_id"]),
        nickname: first_string(
            object,
            &[
                "agentNickname",
                "agent_nickname",
                "receiverAgentNickname",
                "receiver_agent_nickname",
            ],
        ),
        role: sanitize_role(first_string(
            object,
            &[
                "agentRole",
                "agent_role",
                "receiverAgentRole",
                "receiver_agent_role",
                "agentType",
                "agent_type",
            ],
        )),
        model: first_string(
            object,
            &[
                "model",
                "modelName",
                "model_name",
                "requestedModel",
                "requested_model",
            ],
        ),
        prompt: first_string(object, &["prompt", "task", "message"]),
        status: first_string(object, &["status", "state"]),
        message: first_string(
            object,
            &["summary", "message", "latestUpdate", "latest_update"],
        ),
        ..SubagentIdentity::default()
    }
}

pub(crate) fn decode_agent_states(item: &Value) -> Vec<SubagentIdentity> {
    let keyed = [
        "statuses",
        "agentsStates",
        "agents_states",
        "agentStates",
        "agent_states",
    ]
    .iter()
    .find_map(|key| item.get(*key).and_then(Value::as_object));
    if let Some(states) = keyed {
        return states
            .iter()
            .filter_map(|(raw_thread_id, value)| {
                let object = record(Some(value));
                let thread_id = Some(raw_thread_id.trim())
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .or_else(|| first_string(object, &["threadId", "thread_id"]))?;
                Some(agent_state(thread_id, object))
            })
            .collect();
    }
    let Some(values) = ["agentStatuses", "agent_statuses", "statuses"]
        .iter()
        .find_map(|key| item.get(*key).and_then(Value::as_array))
    else {
        return Vec::new();
    };
    values
        .iter()
        .filter_map(|value| {
            let object = record(Some(value));
            let thread_id = first_string(object, &["threadId", "thread_id"])?;
            Some(agent_state(thread_id, object))
        })
        .collect()
}

fn push_unique(target: &mut Vec<String>, seen: &mut HashSet<String>, id: Option<String>) {
    if let Some(id) = id {
        if seen.insert(id.clone()) {
            target.push(id);
        }
    }
}

/// Every provider conversation a collab item names, in payload order.
pub(crate) fn collect_subagent_provider_thread_ids(item: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    for id in decode_receiver_thread_ids(item) {
        push_unique(&mut ids, &mut seen, Some(id));
    }
    let receivers = ids.clone();
    for agent in decode_receiver_agents(item, &receivers) {
        push_unique(&mut ids, &mut seen, agent.provider_thread_id);
    }
    for state in decode_agent_states(item) {
        push_unique(&mut ids, &mut seen, state.provider_thread_id);
    }
    push_unique(
        &mut ids,
        &mut seen,
        source_identity(item).and_then(|s| s.provider_thread_id),
    );
    push_unique(
        &mut ids,
        &mut seen,
        first_string(
            Some(item),
            &[
                "newThreadId",
                "new_thread_id",
                "receiverThreadId",
                "receiver_thread_id",
            ],
        ),
    );
    ids
}

/// Every identity hint a collab item carries.
pub(crate) fn extract_subagent_identity_hints(item: &Value) -> Vec<SubagentIdentity> {
    let mut hints: Vec<SubagentIdentity> = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |hint: Option<SubagentIdentity>| {
        if let Some(hint) = hint {
            if seen.insert(hint.dedupe_key()) {
                hints.push(hint);
            }
        }
    };
    push(source_identity(item));
    push(Some(SubagentIdentity {
        provider_thread_id: first_string(
            Some(item),
            &[
                "newThreadId",
                "new_thread_id",
                "receiverThreadId",
                "receiver_thread_id",
                "threadId",
                "thread_id",
            ],
        ),
        agent_id: first_string(
            Some(item),
            &[
                "newAgentId",
                "new_agent_id",
                "receiverAgentId",
                "receiver_agent_id",
                "agentId",
                "agent_id",
            ],
        ),
        nickname: first_string(
            Some(item),
            &[
                "newAgentNickname",
                "new_agent_nickname",
                "receiverAgentNickname",
                "receiver_agent_nickname",
                "agentNickname",
                "agent_nickname",
                "nickname",
            ],
        ),
        role: sanitize_role(first_string(
            Some(item),
            &[
                "newAgentRole",
                "new_agent_role",
                "receiverAgentRole",
                "receiver_agent_role",
                "agentRole",
                "agent_role",
                "agentType",
                "agent_type",
            ],
        )),
        ..SubagentIdentity::default()
    }));
    let receivers = decode_receiver_thread_ids(item);
    for agent in decode_receiver_agents(item, &receivers) {
        push(Some(agent));
    }
    for state in decode_agent_states(item) {
        push(Some(state));
    }
    hints.retain(SubagentIdentity::names_anyone);
    hints
}

fn merge_identity(
    existing: Option<&SubagentIdentity>,
    incoming: &SubagentIdentity,
) -> SubagentIdentity {
    let existing_model = existing.and_then(|e| e.model.clone());
    let existing_hint = existing.and_then(|e| e.model_is_requested_hint);
    let (model, model_is_requested_hint) = match &incoming.model {
        None => (existing_model, existing_hint),
        // A requested model never replaces a resolved one.
        Some(_)
            if incoming.model_is_requested_hint == Some(true)
                && existing_model.is_some()
                && existing_hint != Some(true) =>
        {
            (existing_model, existing_hint)
        }
        Some(model) => (Some(model.clone()), incoming.model_is_requested_hint),
    };
    let pick = |a: &Option<String>, b: Option<&Option<String>>| {
        a.clone().or_else(|| b.and_then(Clone::clone))
    };
    SubagentIdentity {
        provider_thread_id: pick(
            &incoming.provider_thread_id,
            existing.map(|e| &e.provider_thread_id),
        ),
        agent_id: pick(&incoming.agent_id, existing.map(|e| &e.agent_id)),
        nickname: pick(&incoming.nickname, existing.map(|e| &e.nickname)),
        role: pick(&incoming.role, existing.map(|e| &e.role)),
        model,
        effort: pick(&incoming.effort, existing.map(|e| &e.effort)),
        background: incoming
            .background
            .or_else(|| existing.and_then(|e| e.background)),
        prompt: pick(&incoming.prompt, existing.map(|e| &e.prompt)),
        status: pick(&incoming.status, existing.map(|e| &e.status)),
        message: pick(&incoming.message, existing.map(|e| &e.message)),
        model_is_requested_hint,
    }
}

/// Identity hints indexed by provider conversation and by agent id.
#[derive(Debug, Default)]
pub(crate) struct SubagentIdentityDirectory {
    by_provider_thread_id: HashMap<String, SubagentIdentity>,
    by_agent_id: HashMap<String, SubagentIdentity>,
}

impl SubagentIdentityDirectory {
    pub(crate) fn build(hints: &[SubagentIdentity]) -> Self {
        let mut directory = Self::default();
        for hint in hints {
            directory.upsert(hint);
        }
        directory
    }

    fn upsert(&mut self, hint: &SubagentIdentity) {
        let thread_id = hint
            .provider_thread_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let agent_id = hint
            .agent_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if thread_id.is_none()
            && agent_id.is_none()
            && hint.nickname.is_none()
            && hint.role.is_none()
        {
            return;
        }
        let by_thread = thread_id
            .as_ref()
            .and_then(|id| self.by_provider_thread_id.get(id));
        let by_agent = agent_id.as_ref().and_then(|id| self.by_agent_id.get(id));
        let existing = match by_agent {
            Some(agent) => Some(merge_identity(by_thread, agent)),
            None => by_thread.cloned(),
        };
        let mut incoming = hint.clone();
        if thread_id.is_some() {
            incoming.provider_thread_id = thread_id.clone();
        }
        if agent_id.is_some() {
            incoming.agent_id = agent_id.clone();
        }
        let merged = merge_identity(existing.as_ref(), &incoming);
        if let Some(id) = thread_id {
            self.by_provider_thread_id.insert(id, merged.clone());
        }
        if let Some(id) = agent_id {
            self.by_agent_id.insert(id, merged.clone());
        }
        if let (Some(thread), Some(agent)) = (&merged.provider_thread_id, &merged.agent_id) {
            self.by_provider_thread_id
                .insert(thread.clone(), merged.clone());
            self.by_agent_id.insert(agent.clone(), merged.clone());
        }
    }

    pub(crate) fn resolve(
        &self,
        provider_thread_id: Option<&str>,
        agent_id: Option<&str>,
    ) -> Option<SubagentIdentity> {
        let thread_id = provider_thread_id.map(str::trim).filter(|s| !s.is_empty());
        let agent_id = agent_id.map(str::trim).filter(|s| !s.is_empty());
        let thread_entry = thread_id.and_then(|id| self.by_provider_thread_id.get(id));
        let agent_entry = agent_id.and_then(|id| self.by_agent_id.get(id));
        if thread_entry.is_none() && agent_entry.is_none() {
            return None;
        }
        let mut incoming = thread_entry.cloned().unwrap_or_default();
        incoming.provider_thread_id = thread_entry
            .and_then(|e| e.provider_thread_id.clone())
            .or_else(|| agent_entry.and_then(|e| e.provider_thread_id.clone()))
            .or_else(|| thread_id.map(ToString::to_string));
        incoming.agent_id = thread_entry
            .and_then(|e| e.agent_id.clone())
            .or_else(|| agent_entry.and_then(|e| e.agent_id.clone()))
            .or_else(|| agent_id.map(ToString::to_string));
        Some(merge_identity(agent_entry, &incoming))
    }
}

/// The identity a collab item gives one provider conversation.
pub(crate) fn subagent_identity_for(
    item: &Value,
    provider_thread_id: &str,
) -> Option<SubagentIdentity> {
    SubagentIdentityDirectory::build(&extract_subagent_identity_hints(item))
        .resolve(Some(provider_thread_id), None)
}

// ---------------------------------------------------------------------------
// Titles
// ---------------------------------------------------------------------------

/// The first line of a subagent's prompt, collapsed and clipped; never a raw provider id.
pub(crate) fn subagent_prompt_title(prompt: Option<&str>) -> Option<String> {
    let first_line = prompt?
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let collapsed = first_line.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > SUBAGENT_PROMPT_TITLE_MAX_CHARS {
        let clipped: String = collapsed
            .chars()
            .take(SUBAGENT_PROMPT_TITLE_MAX_CHARS - 1)
            .collect();
        Some(format!("{}…", clipped.trim_end()))
    } else {
        Some(collapsed)
    }
}

pub(crate) fn subagent_thread_title(
    nickname: Option<&str>,
    role: Option<&str>,
    prompt: Option<&str>,
) -> String {
    match (nickname, role) {
        (Some(nickname), Some(role)) => return format!("{nickname} [{role}]"),
        (Some(nickname), None) => return nickname.to_string(),
        _ => {}
    }
    match (subagent_prompt_title(prompt), role) {
        (Some(title), Some(role)) => format!("{title} [{role}]"),
        (Some(title), None) => title,
        (None, Some(role)) => format!("Subagent [{role}]"),
        (None, None) => "Subagent".to_string(),
    }
}

/// "Subagent" or an older "Subagent <provider id>" title a later identity may replace.
fn is_placeholder_subagent_title(title: &str) -> bool {
    let title = title.trim();
    title == "Subagent"
        || title
            .strip_prefix("Subagent ")
            .is_some_and(|rest| !rest.is_empty() && !rest.chars().any(char::is_whitespace))
}

/// The title an existing child should move to, or `None` to keep it. A nickname always wins;
/// without one a prompt title only replaces a placeholder.
fn next_subagent_thread_title(
    existing_title: &str,
    existing_nickname: Option<&str>,
    existing_role: Option<&str>,
    identity: Option<&SubagentIdentity>,
) -> Option<String> {
    let identity_nickname = identity.and_then(|i| i.nickname.as_deref());
    let identity_role = identity.and_then(|i| i.role.as_deref());
    let identity_prompt = identity.and_then(|i| i.prompt.as_deref());
    let nickname = identity_nickname.or(existing_nickname);
    let role = identity_role.or(existing_role);
    let next = if nickname.is_some() {
        (identity_nickname.is_some() || identity_role.is_some())
            .then(|| subagent_thread_title(nickname, role, None))
    } else if is_placeholder_subagent_title(existing_title) {
        (identity_prompt.is_some() || identity_role.is_some())
            .then(|| subagent_thread_title(None, role, identity_prompt))
    } else {
        None
    };
    next.filter(|title| title != existing_title)
}

// ---------------------------------------------------------------------------
// Materialization
// ---------------------------------------------------------------------------

enum SlotClaim {
    Admitted,
    Refused {
        budget_key: String,
        first_overflow: bool,
    },
}

/// Creates and updates the provider-native child threads of one parent turn.
pub(crate) struct NativeSubagentMaterializer {
    parent_thread_id: String,
    source_turn_id: String,
    budget_initialized: bool,
    admitted: HashSet<String>,
    overflow_notice_attempted: bool,
    /// Children at work, whose session and turn say so.
    working: HashSet<String>,
}

fn ended_session(status: &str) -> &'static str {
    match status {
        "completed" => "ready",
        "failed" => "error",
        _ => "interrupted",
    }
}

fn end_child_session(state: &AppState, child: &str, status: &str, error: Option<&str>) {
    let (provider, instance, mode) = existing_thread_session_meta(state, child);
    settle_thread_session(
        state,
        child,
        ended_session(status),
        provider.as_deref(),
        instance.as_deref(),
        mode.as_deref(),
        error,
    );
}

/// Shows a child as running in `turn_id`. False when it has no thread.
fn begin_child_session(state: &AppState, child: &str, turn_id: &str) -> bool {
    let (provider, instance, mode) = existing_thread_session_meta(state, child);
    let mode = mode.as_deref().unwrap_or("full-access");
    let now = now_iso_millis();
    {
        let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) else {
            return false;
        };
        let begun = db.begin_subagent_turn(child, turn_id, &now).and_then(|begun| {
            if begun {
                let (provider, instance) = (provider.as_deref(), instance.as_deref());
                let turn = Some(turn_id);
                db.upsert_thread_session(child, "running", provider, instance, mode, turn, None, &now)?;
            }
            Ok(begun)
        });
        match begun {
            Ok(true) => {}
            Ok(false) => return false,
            Err(error) => {
                tracing::warn!(thread_id = %child, %error, "could not show a subagent as running");
                return false;
            }
        }
    }
    let session = json!({
        "threadId": child,
        "status": "running",
        "providerName": provider,
        "providerInstanceId": instance,
        "runtimeMode": mode,
        "activeTurnId": turn_id,
        "lastError": null,
        "lastActivityAt": now,
        "lastProgressAt": now,
        "updatedAt": now,
    });
    let payload = json!({ "threadId": child, "session": session });
    let seq = emit_domain_event(state, "thread", child, "thread.session-set", None, payload);
    emit_shell_thread_upserted(state, child, seq);
    true
}

fn command_receipt_exists(state: &AppState, command_id: &str) -> bool {
    state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok())
        .and_then(|db| db.get_command_receipt(command_id).ok().flatten())
        .is_some()
}

impl NativeSubagentMaterializer {
    pub(crate) fn new(parent_thread_id: &str, source_turn_id: &str) -> Self {
        Self {
            parent_thread_id: parent_thread_id.to_string(),
            source_turn_id: source_turn_id.to_string(),
            budget_initialized: false,
            admitted: HashSet::new(),
            overflow_notice_attempted: false,
            working: HashSet::new(),
        }
    }

    /// Children launched from now on belong to the turn `source_turn_id`.
    pub(crate) fn next_turn(&mut self, source_turn_id: &str) {
        self.source_turn_id = source_turn_id.to_string();
        self.budget_initialized = false;
        self.overflow_notice_attempted = false;
    }

    /// Shows a subagent as running, like any thread at work: its session runs the turn its rows
    /// belong to. Nothing happens for one that runs already or has no thread.
    pub(crate) fn begin(&mut self, state: &AppState, provider_thread_id: &str, turn_id: &str) {
        let child = self.child_thread_id(provider_thread_id);
        if !self.working.contains(&child) && begin_child_session(state, &child, turn_id) {
            self.working.insert(child);
        }
    }

    /// Ends what [`Self::begin`] began. `status` is `completed`, `failed` or `stopped`.
    pub(crate) fn settle(
        &mut self,
        state: &AppState,
        provider_thread_id: &str,
        status: &str,
        error: Option<&str>,
    ) {
        let child = self.child_thread_id(provider_thread_id);
        if self.working.remove(&child) {
            end_child_session(state, &child, status, error);
        }
    }

    /// [`Self::settle`] for the subagents that end with the turn.
    pub(crate) fn settle_all(&mut self, state: &AppState, status: &str) {
        for child in self.working.drain() {
            end_child_session(state, &child, status, None);
        }
    }

    #[cfg(test)]
    pub(crate) fn is_working(&self, provider_thread_id: &str) -> bool {
        self.working.contains(&self.child_thread_id(provider_thread_id))
    }

    pub(crate) fn parent_thread_id(&self) -> &str {
        &self.parent_thread_id
    }

    pub(crate) fn child_thread_id(&self, provider_thread_id: &str) -> String {
        format!("subagent:{}:{}", self.parent_thread_id, provider_thread_id)
    }

    fn claim_slot(&mut self, state: &AppState, child_thread_id: &str) -> SlotClaim {
        if !self.budget_initialized {
            if let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) {
                if let Ok(ids) = db.list_child_thread_ids_by_parent(
                    &self.parent_thread_id,
                    Some(&self.source_turn_id),
                ) {
                    self.admitted.extend(ids);
                }
            }
            self.budget_initialized = true;
        }
        if self.admitted.contains(child_thread_id) {
            return SlotClaim::Admitted;
        }
        if self.admitted.len() >= MAX_NATIVE_CHILDREN_PER_PARENT_TURN {
            let first_overflow = !self.overflow_notice_attempted;
            self.overflow_notice_attempted = true;
            return SlotClaim::Refused {
                budget_key: format!("{}:{}", self.parent_thread_id, self.source_turn_id),
                first_overflow,
            };
        }
        self.admitted.insert(child_thread_id.to_string());
        SlotClaim::Admitted
    }

    /// Tells the parent once per turn that further subagents run without a thread. The
    /// deterministic command id keeps the notice single across restarts and retries.
    fn publish_overflow_notice(&self, state: &AppState, budget_key: &str) {
        let command_id = format!("provider:native-child-overflow:{budget_key}");
        if command_receipt_exists(state, &command_id) {
            return;
        }
        let activity_id = format!("provider-native-child-overflow:{budget_key}");
        let now = now_iso_millis();
        let summary = format!(
            "Subagent limit reached: Saint shows up to {MAX_NATIVE_CHILDREN_PER_PARENT_TURN} subagents per turn. Additional subagents keep running, but their work is not shown."
        );
        let payload = json!({
            "source": NATIVE_CHILD_CREATION_SOURCE,
            "cap": MAX_NATIVE_CHILDREN_PER_PARENT_TURN,
        });
        if let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) {
            let _ = db.insert_thread_activity(
                &activity_id,
                &self.parent_thread_id,
                Some(&self.source_turn_id),
                "error",
                "subagent.materialization.capped",
                &summary,
                &payload.to_string(),
                None,
                &now,
            );
        }
        let seq = emit_domain_event(
            state,
            "thread",
            &self.parent_thread_id,
            "thread.activity-appended",
            Some(&command_id),
            json!({
                "threadId": self.parent_thread_id,
                "activity": {
                    "id": activity_id,
                    "tone": "error",
                    "kind": "subagent.materialization.capped",
                    "summary": summary,
                    "payload": payload,
                    "turnId": self.source_turn_id,
                    "createdAt": now,
                },
            }),
        );
        record_command_receipt(
            state,
            Some(&command_id),
            "thread",
            &self.parent_thread_id,
            seq,
        );
    }

    /// TypeScript `ensureSubagentThread`: returns the child thread a provider conversation
    /// writes to, creating or updating it. `None` drops the conversation's events: the parent
    /// is gone, the child was deleted (it stays deleted), or the per-turn cap refused it.
    pub(crate) fn ensure_child(
        &mut self,
        state: &AppState,
        provider_thread_id: &str,
        identity: Option<&SubagentIdentity>,
        spawned_by_thread_id: Option<&str>,
    ) -> Option<String> {
        let provider_thread_id = provider_thread_id.trim();
        if provider_thread_id.is_empty() {
            return None;
        }
        let child_thread_id = self.child_thread_id(provider_thread_id);
        let (parent, existing, deleted) = {
            let db = state.db.as_ref()?.lock().ok()?;
            let parent = db
                .get_thread_shell_json(&self.parent_thread_id)
                .ok()
                .flatten();
            let existing = db.get_thread_shell_json(&child_thread_id).ok().flatten();
            let deleted = existing.is_none()
                && db
                    .thread_exists_including_deleted(&child_thread_id)
                    .unwrap_or(false);
            (parent, existing, deleted)
        };
        let parent = parent?;
        let parent_model_selection = parent.get("modelSelection").cloned().unwrap_or(Value::Null);
        // The parent's selection keeps its capability flags when the models match; a
        // diverging subagent model only replaces the model.
        let resolved_model_selection = identity
            .filter(|i| i.model_is_requested_hint != Some(true))
            .and_then(|i| i.model.as_deref())
            .map(|model| {
                let mut selection = parent_model_selection.clone();
                if selection.get("model").and_then(Value::as_str) != Some(model) {
                    if let Some(obj) = selection.as_object_mut() {
                        obj.insert("model".into(), json!(model));
                    }
                }
                selection
            });
        let now = now_iso_millis();

        let Some(existing) = existing else {
            if deleted {
                tracing::debug!(thread_id = %child_thread_id, "skipped deleted provider-native subagent thread");
                return None;
            }
            match self.claim_slot(state, &child_thread_id) {
                SlotClaim::Admitted => {}
                SlotClaim::Refused {
                    budget_key,
                    first_overflow,
                } => {
                    tracing::warn!(
                        parent_thread_id = %self.parent_thread_id,
                        thread_id = %child_thread_id,
                        cap = MAX_NATIVE_CHILDREN_PER_PARENT_TURN,
                        "capped provider-native subagents"
                    );
                    if first_overflow {
                        self.publish_overflow_notice(state, &budget_key);
                    }
                    return None;
                }
            }
            let command_id = format!("provider:subagent-thread-create:{child_thread_id}");
            if command_receipt_exists(state, &command_id) {
                // Created before (a replayed spawn) and no longer readable: leave it.
                return None;
            }
            let source_thread_id = spawned_by_thread_id
                .filter(|id| *id != child_thread_id)
                .unwrap_or(&self.parent_thread_id);
            let nickname = identity.and_then(|i| i.nickname.as_deref());
            let role = identity.and_then(|i| i.role.as_deref());
            let prompt = identity.and_then(|i| i.prompt.as_deref());
            let mut command = json!({
                "type": "thread.create",
                "commandId": command_id,
                "threadId": child_thread_id,
                "projectId": parent.get("projectId").cloned().unwrap_or(Value::Null),
                "title": subagent_thread_title(nickname, role, prompt),
                "modelSelection": resolved_model_selection.unwrap_or(parent_model_selection),
                "runtimeMode": parent.get("runtimeMode").cloned().unwrap_or(Value::Null),
                "interactionMode": parent.get("interactionMode").cloned().unwrap_or(Value::Null),
                "envMode": parent.get("envMode").cloned().unwrap_or(Value::Null),
                "branch": parent.get("branch").cloned().unwrap_or(Value::Null),
                "worktreePath": parent.get("worktreePath").cloned().unwrap_or(Value::Null),
                "parentThreadId": self.parent_thread_id,
                "creationSource": NATIVE_CHILD_CREATION_SOURCE,
                "sourceThreadId": source_thread_id,
                "sourceTurnId": self.source_turn_id,
                "subagentAgentId": identity.and_then(|i| i.agent_id.clone()),
                "subagentNickname": nickname,
                "subagentRole": role,
                "createdAt": now,
            });
            if let Some(dir) = parent.get("workingDirectory").filter(|v| v.is_string()) {
                command["workingDirectory"] = dir.clone();
            }
            return match apply_thread_create(
                state,
                "thread.create",
                &command,
                Some(&command_id),
                &now,
            ) {
                Ok(_) => Some(child_thread_id),
                Err(error) => {
                    tracing::warn!(thread_id = %child_thread_id, error = ?error, "could not create provider-native subagent thread");
                    None
                }
            };
        };

        // Existing child: apply what this event adds, and nothing when it adds nothing.
        let existing_str = |key: &str| existing.get(key).and_then(Value::as_str);
        let mut patch = serde_json::Map::new();
        if let Some(title) = next_subagent_thread_title(
            existing_str("title").unwrap_or(""),
            existing_str("subagentNickname"),
            existing_str("subagentRole"),
            identity,
        ) {
            patch.insert("title".into(), json!(title));
        }
        if let Some(selection) = resolved_model_selection {
            if existing.pointer("/modelSelection/model") != selection.get("model") {
                patch.insert("modelSelection".into(), selection);
            }
        }
        if let Some(identity) = identity {
            for (key, value) in [
                ("subagentAgentId", identity.agent_id.as_deref()),
                ("subagentNickname", identity.nickname.as_deref()),
                ("subagentRole", identity.role.as_deref()),
            ] {
                if let Some(value) = value.filter(|v| existing_str(key) != Some(*v)) {
                    patch.insert(key.into(), json!(value));
                }
            }
        }
        if !patch.is_empty() {
            if existing_str("parentThreadId") != Some(self.parent_thread_id.as_str()) {
                patch.insert("parentThreadId".into(), json!(self.parent_thread_id));
            }
            let command_id = format!(
                "provider:subagent-thread-meta-update:{child_thread_id}:{}",
                Uuid::new_v4()
            );
            patch.insert("type".into(), json!("thread.meta.update"));
            patch.insert("commandId".into(), json!(command_id));
            patch.insert("threadId".into(), json!(child_thread_id));
            if let Err(error) =
                apply_thread_meta_update(state, &Value::Object(patch), Some(&command_id), &now)
            {
                tracing::warn!(thread_id = %child_thread_id, error = ?error, "could not update provider-native subagent thread");
            }
        }
        Some(child_thread_id)
    }

    /// Materializes every receiver a collab tool item names. `event_provider_thread_id` /
    /// `event_provider_parent_thread_id` are the conversation the item came from and its
    /// launcher: a nested spawn records the spawning child as its source, and the launching
    /// conversation named as a receiver is never a subagent of its own subagent.
    pub(crate) fn handle_collab_item(
        &mut self,
        state: &AppState,
        item: &Value,
        event_provider_thread_id: Option<&str>,
        event_provider_parent_thread_id: Option<&str>,
    ) -> Vec<String> {
        let spawning_thread_id = match (event_provider_thread_id, event_provider_parent_thread_id) {
            (Some(thread), Some(parent)) if thread != parent => Some(self.child_thread_id(thread)),
            _ => None,
        };
        let directory = SubagentIdentityDirectory::build(&extract_subagent_identity_hints(item));
        collect_subagent_provider_thread_ids(item)
            .into_iter()
            .filter(|receiver| Some(receiver.as_str()) != event_provider_parent_thread_id)
            .filter_map(|receiver| {
                let identity = directory.resolve(Some(&receiver), None);
                self.ensure_child(
                    state,
                    &receiver,
                    identity.as_ref(),
                    spawning_thread_id.as_deref(),
                )
            })
            .collect()
    }

    /// Records a subagent's brief (or a later message it received) on its child thread as a
    /// user message sent by the launching agent. Replays of the same message are no-ops.
    pub(crate) fn record_brief(
        &self,
        state: &AppState,
        child_thread_id: &str,
        brief_key: &str,
        text: &str,
    ) {
        let text = text.trim();
        if text.is_empty() || child_thread_id == self.parent_thread_id {
            return;
        }
        let command_id = format!("provider:subagent-brief:{child_thread_id}:{brief_key}");
        if command_receipt_exists(state, &command_id) {
            return;
        }
        let message_id = format!("subagent-brief:{child_thread_id}:{brief_key}");
        let now = now_iso_millis();
        if let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) {
            let _ = db.upsert_thread_message_full(
                child_thread_id,
                &message_id,
                None,
                "user",
                text,
                false,
                None,
                None,
                None,
                "native",
                None,
                Some("agent"),
                &now,
                &now,
            );
        }
        let seq = emit_domain_event(
            state,
            "thread",
            child_thread_id,
            "thread.message-sent",
            Some(&command_id),
            json!({
                "threadId": child_thread_id,
                "messageId": message_id,
                "role": "user",
                "text": text,
                "dispatchOrigin": "agent",
                "turnId": Value::Null,
                "streaming": false,
                "source": "native",
                "createdAt": now,
                "updatedAt": now,
            }),
        );
        record_command_receipt(state, Some(&command_id), "thread", child_thread_id, seq);
        emit_shell_thread_upserted(state, child_thread_id, seq);
    }
}

// ---------------------------------------------------------------------------
// Per-child transcript streams
// ---------------------------------------------------------------------------

/// Streaming state of one child conversation: its assistant text segments and reasoning rows.
pub(crate) struct ChildConversationStream {
    thread_id: String,
    turn_id: String,
    accumulated: String,
    segment: AssistantSegment,
    current_text_item: Option<String>,
    reasoning: ReasoningTracker,
    current_reasoning: Option<(String, i64)>,
    streamed_text: bool,
    thinking_streamed: bool,
    calls: crate::tool_rows::ClaudeCalls,
    /// Its subagent ended, and said nothing since.
    ended: bool,
}

impl ChildConversationStream {
    fn new(thread_id: &str, turn_id: &str) -> Self {
        Self {
            thread_id: thread_id.to_string(),
            turn_id: turn_id.to_string(),
            accumulated: String::new(),
            segment: AssistantSegment::new(&format!("msg-{}", Uuid::new_v4()), &now_iso_millis()),
            current_text_item: None,
            reasoning: ReasoningTracker::new(thread_id, turn_id),
            current_reasoning: None,
            streamed_text: false,
            thinking_streamed: false,
            calls: Default::default(),
            ended: false,
        }
    }

    /// Starts over in `turn_id`, still knowing what was launched in the background.
    fn renew(&mut self, thread_id: &str, turn_id: &str) {
        let calls = std::mem::take(&mut self.calls);
        *self = Self { calls, ended: self.ended, ..Self::new(thread_id, turn_id) };
    }

    /// Finalizes the open message, reasoning row and tool calls.
    fn finish<FSeal, FReason, FAct>(
        &mut self,
        state: &AppState,
        finished: bool,
        seal: &FSeal,
        emit_reasoning: &FReason,
        emit_act: &FAct,
    ) where
        FSeal: Fn(&AppState, &str, &str, &SealedSegment),
        FReason: Fn(&AppState, &str, &str, &ReasoningActivity),
        FAct: Fn(&AppState, &str, &str, &str, &str, &str, Value),
    {
        let (child, turn_id) = (self.thread_id.clone(), self.turn_id.clone());
        self.settle_reasoning(state, &turn_id, emit_reasoning);
        for row in self.calls.close(finished) {
            let (kind, summary) = (row.kind, &row.summary);
            emit_act(state, &child, &turn_id, "tool", kind, summary, row.payload);
        }
        self.seal_text(state, &turn_id, seal);
    }

    /// Appends streamed assistant text; a new provider item starts a new message.
    pub(crate) fn push_text<FDelta, FSeal>(
        &mut self,
        state: &AppState,
        turn_id: &str,
        item_id: Option<&str>,
        delta: &str,
        emit_delta: &FDelta,
        seal: &FSeal,
    ) where
        FDelta: Fn(&AppState, &str, &str, &str, &str, &str, &str),
        FSeal: Fn(&AppState, &str, &str, &SealedSegment),
    {
        if delta.is_empty() {
            return;
        }
        if let Some(item_id) = item_id {
            if self
                .current_text_item
                .as_deref()
                .is_some_and(|current| current != item_id)
            {
                self.segment.mark_break();
            }
            self.current_text_item = Some(item_id.to_string());
        }
        if let Some(sealed) = self
            .segment
            .before_text(&mut self.accumulated, &now_iso_millis())
        {
            seal(state, &self.thread_id, turn_id, &sealed);
        }
        self.accumulated.push_str(delta);
        emit_delta(
            state,
            &self.thread_id,
            turn_id,
            &self.segment.msg_id,
            &self.segment.created_at,
            delta,
            &self.accumulated,
        );
    }

    /// Non-text output happened; the next text starts a new message.
    pub(crate) fn mark_break(&mut self) {
        self.segment.mark_break();
    }

    /// Finalizes the message being streamed, if any.
    pub(crate) fn seal_text<FSeal>(&mut self, state: &AppState, turn_id: &str, seal: &FSeal)
    where
        FSeal: Fn(&AppState, &str, &str, &SealedSegment),
    {
        if self.accumulated.is_empty() {
            return;
        }
        let sealed = SealedSegment {
            msg_id: std::mem::replace(&mut self.segment.msg_id, format!("msg-{}", Uuid::new_v4())),
            created_at: self.segment.created_at.clone(),
            text: std::mem::take(&mut self.accumulated),
        };
        self.segment.created_at = now_iso_millis();
        self.current_text_item = None;
        seal(state, &self.thread_id, turn_id, &sealed);
    }

    pub(crate) fn push_reasoning<FReason>(
        &mut self,
        state: &AppState,
        turn_id: &str,
        chunk: &str,
        emit_reasoning: &FReason,
    ) where
        FReason: Fn(&AppState, &str, &str, &ReasoningActivity),
    {
        self.segment.mark_break();
        if let Some(row) = self
            .reasoning
            .push(chunk, &now_iso_millis(), std::time::Instant::now())
        {
            emit_reasoning(state, &self.thread_id, turn_id, &row);
        }
    }

    pub(crate) fn settle_reasoning<FReason>(
        &mut self,
        state: &AppState,
        turn_id: &str,
        emit_reasoning: &FReason,
    ) where
        FReason: Fn(&AppState, &str, &str, &ReasoningActivity),
    {
        self.current_reasoning = None;
        if let Some(row) = self.reasoning.settle("completed") {
            emit_reasoning(state, &self.thread_id, turn_id, &row);
        }
    }
}

/// The child conversations of one turn, keyed by child thread id.
pub(crate) struct ChildConversationStreams {
    turn_id: String,
    streams: HashMap<String, ChildConversationStream>,
}

impl ChildConversationStreams {
    pub(crate) fn new(turn_id: &str) -> Self {
        Self {
            turn_id: turn_id.to_string(),
            streams: HashMap::new(),
        }
    }

    /// Conversations that start from now on belong to `turn_id`; the others keep their turn.
    pub(crate) fn next_turn(&mut self, turn_id: &str) {
        self.turn_id = turn_id.to_string();
        for (child, stream) in &mut self.streams {
            if stream.ended {
                stream.renew(child, turn_id);
            }
        }
    }

    /// Finishes what a subagent that ended left open, and returns the subagents it waited for:
    /// they end with it. What it launched in the background goes on.
    pub(crate) fn end_child<FSeal, FReason, FAct>(
        &mut self,
        state: &AppState,
        child_thread_id: &str,
        finished: bool,
        seal: &FSeal,
        emit_reasoning: &FReason,
        emit_act: &FAct,
    ) -> Vec<String>
    where
        FSeal: Fn(&AppState, &str, &str, &SealedSegment),
        FReason: Fn(&AppState, &str, &str, &ReasoningActivity),
        FAct: Fn(&AppState, &str, &str, &str, &str, &str, Value),
    {
        let Some(stream) = self.streams.get_mut(child_thread_id) else {
            return Vec::new();
        };
        let waited_for = stream.calls.open_subagents();
        stream.finish(state, finished, seal, emit_reasoning, emit_act);
        stream.renew(child_thread_id, &self.turn_id);
        stream.ended = true;
        waited_for
    }

    /// See [`crate::tool_rows::ClaudeCalls::set_background`].
    pub(crate) fn set_background(&mut self, tool_use_id: &str, background: bool) {
        for stream in self.streams.values_mut() {
            stream.calls.set_background(tool_use_id, background);
        }
    }

    /// The turn a child's conversation belongs to.
    pub(crate) fn turn_of(&self, child_thread_id: &str) -> &str {
        let stream = self.streams.get(child_thread_id);
        stream.map_or(&self.turn_id, |stream| &stream.turn_id)
    }

    /// The child thread whose open calls satisfy `matches`.
    pub(crate) fn caller(
        &self,
        matches: impl Fn(&crate::tool_rows::ClaudeCalls) -> bool,
    ) -> Option<String> {
        let mut streams = self.streams.iter();
        let (child, _) = streams.find(|(_, stream)| matches(&stream.calls))?;
        Some(child.clone())
    }

    /// An open call of any subagent: its tool and input.
    pub(crate) fn call(&self, tool_use_id: &str) -> Option<&(String, Value)> {
        let mut streams = self.streams.values();
        streams.find_map(|stream| stream.calls.call(tool_use_id))
    }

    /// The new row of a launch that a subagent made, with its thread and turn.
    pub(crate) fn set_effort(
        &mut self,
        tool_use_id: &str,
        effort: &str,
    ) -> Option<(String, String, crate::tool_rows::ToolRow)> {
        self.streams.iter_mut().find_map(|(child, stream)| {
            let row = stream.calls.set_effort(tool_use_id, effort)?;
            Some((child.clone(), stream.turn_id.clone(), row))
        })
    }

    /// How a background subagent ended, on the thread that launched it.
    pub(crate) fn agent_finished(
        &mut self,
        tool_use_id: &str,
        status: &str,
    ) -> Option<(String, crate::tool_rows::ToolRow)> {
        self.streams.iter_mut().find_map(|(child, stream)| {
            let row = stream.calls.agent_finished(tool_use_id, status)?;
            Some((child.clone(), row))
        })
    }

    pub(crate) fn stream(&mut self, child_thread_id: &str) -> &mut ChildConversationStream {
        let turn_id = self.turn_id.clone();
        let stream = self
            .streams
            .entry(child_thread_id.to_string())
            .or_insert_with(|| ChildConversationStream::new(child_thread_id, &turn_id));
        stream.ended = false;
        stream
    }

    /// Finalizes every child's open message, reasoning row and tool calls at the end of the turn.
    pub(crate) fn flush<FSeal, FReason, FAct>(
        &mut self,
        state: &AppState,
        finished: bool,
        seal: &FSeal,
        emit_reasoning: &FReason,
        emit_act: &FAct,
    ) where
        FSeal: Fn(&AppState, &str, &str, &SealedSegment),
        FReason: Fn(&AppState, &str, &str, &ReasoningActivity),
        FAct: Fn(&AppState, &str, &str, &str, &str, &str, Value),
    {
        for (_, mut stream) in self.streams.drain() {
            stream.finish(state, finished, seal, emit_reasoning, emit_act);
        }
    }
}

// ---------------------------------------------------------------------------
// Codex app-server child conversations
// ---------------------------------------------------------------------------

/// The provider conversation a Codex notification belongs to.
pub(crate) fn codex_conversation_id(params: &Value) -> Option<String> {
    trimmed(params.get("threadId"))
        .or_else(|| trimmed(params.pointer("/thread/id")))
        .or_else(|| trimmed(params.get("conversationId")))
}

/// Lifecycle notifications of a child conversation that must never touch the parent turn
/// (a child's `turn/completed` would otherwise end the parent's turn).
pub(crate) fn is_suppressed_child_notification(method: &str) -> bool {
    matches!(
        method,
        "thread/started"
            | "thread/status/changed"
            | "thread/archived"
            | "thread/unarchived"
            | "thread/closed"
            | "thread/name/updated"
            | "turn/started"
            | "turn/completed"
            | "turn/aborted"
    )
}

/// Follows the turns of a Codex subagent, which begin and end apart from its parent's.
#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_codex_child_lifecycle<FAct, FReason, FSeal>(
    state: &AppState,
    subagents: &mut NativeSubagentMaterializer,
    streams: &mut ChildConversationStreams,
    provider_thread_id: &str,
    method: &str,
    params: &Value,
    emit_act: &FAct,
    emit_reasoning: &FReason,
    seal: &FSeal,
) where
    FAct: Fn(&AppState, &str, &str, &str, &str, &str, Value),
    FReason: Fn(&AppState, &str, &str, &ReasoningActivity),
    FSeal: Fn(&AppState, &str, &str, &SealedSegment),
{
    let status = match method {
        "turn/started" => {
            let Some(child) = subagents.ensure_child(state, provider_thread_id, None, None) else {
                return;
            };
            let turn_id = streams.turn_of(&child).to_string();
            return subagents.begin(state, provider_thread_id, &turn_id);
        }
        "turn/completed" => match params["turn"]["status"].as_str() {
            Some("failed") => "failed",
            Some("interrupted") => "stopped",
            _ => "completed",
        },
        "turn/aborted" => "stopped",
        _ => return,
    };
    let child = subagents.child_thread_id(provider_thread_id);
    let finished = status == "completed";
    streams.end_child(state, &child, finished, seal, emit_reasoning, emit_act);
    let error = params["turn"]["error"]["message"].as_str();
    subagents.settle(state, provider_thread_id, status, error);
}

/// The collab item a Codex item describes: a collab tool call as is, and a multi-agent v2
/// `subAgentActivity` presented as one (its spawn prompt is encrypted, so the task name from
/// `agentPath` names the child).
pub(crate) fn codex_collab_item(item: &Value) -> Option<Value> {
    let item_type = item
        .get("type")
        .or_else(|| item.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if item_type == "subAgentActivity" {
        let agent_thread_id = trimmed(item.get("agentThreadId"))?;
        let kind = trimmed(item.get("kind"));
        let agent_path = trimmed(item.get("agentPath"));
        let task_name = agent_path.as_deref().and_then(|path| {
            path.split('/')
                .map(str::trim)
                .rfind(|segment| !segment.is_empty())
                .map(ToString::to_string)
        });
        let settled = kind.as_deref().is_some_and(|k| k != "started");
        let mut agent = json!({ "threadId": agent_thread_id });
        if let Some(name) = task_name {
            agent["agentNickname"] = json!(name);
        }
        if let Some(model) = trimmed(item.get("model")) {
            agent["model"] = json!(model);
        }
        if let Some(effort) = trimmed(item.get("reasoningEffort")) {
            agent["reasoningEffort"] = json!(effort);
        }
        let mut collab = json!({
            "type": "collabAgentToolCall",
            "tool": if settled { "subAgentSettled" } else { "spawnAgent" },
            "status": "completed",
            "receiverThreadIds": [agent_thread_id.clone()],
            "receiverAgents": [agent],
        });
        if let Some(id) = trimmed(item.get("id")) {
            collab["id"] = json!(id);
        }
        if settled {
            collab["agentsStates"] = json!({ agent_thread_id: { "status": kind } });
        }
        if let Some(path) = agent_path {
            collab["agentPath"] = json!(path);
        }
        return Some(collab);
    }
    item_type
        .to_ascii_lowercase()
        .contains("collab")
        .then(|| item.clone())
}

/// Where a Codex notification goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CodexNotificationTarget {
    /// The parent turn's own conversation.
    Parent,
    /// A materialized child thread.
    Child {
        thread_id: String,
        provider_thread_id: String,
    },
    /// News of a child conversation's own turns, which must not touch the parent's.
    Lifecycle { provider_thread_id: String },
    /// A child notification that must not reach the parent and has no thread to go to.
    Drop,
}

/// Tracks which Codex conversations are children of the root conversation of a turn.
#[derive(Default)]
pub(crate) struct CodexConversationRouter {
    root_provider_thread_id: Option<String>,
    receiver_parents: HashMap<String, String>,
}

impl CodexConversationRouter {
    pub(crate) fn set_root(&mut self, provider_thread_id: &str) {
        self.root_provider_thread_id = Some(provider_thread_id.to_string());
    }

    fn remember_child(&mut self, child: &str, parent: Option<&str>) {
        if let Some(parent) = parent.filter(|p| *p != child) {
            self.receiver_parents
                .insert(child.to_string(), parent.to_string());
        }
    }

    /// Remembers the receivers a collab item (or `subAgentActivity`) launches, so their later
    /// notifications route as children of the conversation that launched them.
    fn remember_collab_receivers(&mut self, params: &Value) {
        let item = params
            .get("item")
            .filter(|v| v.is_object())
            .unwrap_or(params);
        let item_type = item
            .get("type")
            .or_else(|| item.get("kind"))
            .and_then(Value::as_str);
        let parent = codex_conversation_id(params);
        if item_type == Some("subAgentActivity") {
            if let Some(child) = trimmed(item.get("agentThreadId")) {
                self.remember_child(&child, parent.as_deref());
            }
            return;
        }
        if !matches!(item_type, Some("collabAgentToolCall" | "collabToolCall")) {
            return;
        }
        for child in decode_receiver_thread_ids(item) {
            self.remember_child(&child, parent.as_deref());
        }
    }

    /// `(provider thread, provider parent thread)` of a notification; a parent means a child
    /// conversation. During a running turn an unknown conversation is a child of the root.
    fn resolve(&mut self, params: &Value, turn_running: bool) -> (Option<String>, Option<String>) {
        let provider_thread_id = codex_conversation_id(params);
        let is_root =
            provider_thread_id.is_some() && provider_thread_id == self.root_provider_thread_id;
        if is_root {
            return (provider_thread_id, None);
        }
        let mapped = provider_thread_id
            .as_ref()
            .and_then(|id| self.receiver_parents.get(id))
            .cloned();
        if mapped.is_some() {
            return (provider_thread_id, mapped);
        }
        match (&provider_thread_id, &self.root_provider_thread_id) {
            (Some(child), Some(root)) if turn_running && child != root => {
                let root = root.clone();
                self.remember_child(child, Some(&root));
                (provider_thread_id, Some(root))
            }
            _ => (provider_thread_id, None),
        }
    }

    /// Routes one Codex notification: materializes the children a collab item launches and the
    /// child conversation the notification comes from.
    pub(crate) fn route(
        &mut self,
        state: &AppState,
        subagents: &mut NativeSubagentMaterializer,
        method: &str,
        params: &Value,
        turn_running: bool,
    ) -> CodexNotificationTarget {
        self.remember_collab_receivers(params);
        let (provider_thread_id, provider_parent_thread_id) = self.resolve(params, turn_running);
        let is_child = provider_parent_thread_id.is_some();
        if is_child && is_suppressed_child_notification(method) {
            let turn = method.starts_with("turn/").then_some(provider_thread_id).flatten();
            return turn.map_or(CodexNotificationTarget::Drop, |provider_thread_id| {
                CodexNotificationTarget::Lifecycle { provider_thread_id }
            });
        }
        let collab = matches!(method, "item/started" | "item/updated" | "item/completed")
            .then(|| params.get("item").and_then(codex_collab_item))
            .flatten();
        if let Some(collab) = &collab {
            subagents.handle_collab_item(
                state,
                collab,
                provider_thread_id.as_deref(),
                provider_parent_thread_id.as_deref(),
            );
        }
        let (Some(provider_thread_id), true) = (provider_thread_id, is_child) else {
            return CodexNotificationTarget::Parent;
        };
        let identity = collab
            .as_ref()
            .and_then(|c| subagent_identity_for(c, &provider_thread_id));
        match subagents.ensure_child(state, &provider_thread_id, identity.as_ref(), None) {
            Some(thread_id) => CodexNotificationTarget::Child {
                thread_id,
                provider_thread_id,
            },
            None => CodexNotificationTarget::Drop,
        }
    }
}

/// Text of a Codex `userMessage` item.
fn codex_user_message_text(item: &Value) -> Option<String> {
    if let Some(text) = item.get("text").and_then(Value::as_str) {
        return Some(text.trim().to_string()).filter(|t| !t.is_empty());
    }
    let parts: Vec<&str> = item
        .get("content")
        .and_then(Value::as_array)?
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect();
    Some(parts.join("\n\n").trim().to_string()).filter(|t| !t.is_empty())
}

/// Writes one notification of a Codex child conversation to its child thread.
#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_codex_child_notification<FDelta, FAct, FReason, FSeal>(
    state: &AppState,
    subagents: &NativeSubagentMaterializer,
    streams: &mut ChildConversationStreams,
    child_thread_id: &str,
    method: &str,
    params: &Value,
    emit_delta: &FDelta,
    emit_act: &FAct,
    emit_reasoning: &FReason,
    seal: &FSeal,
) where
    FDelta: Fn(&AppState, &str, &str, &str, &str, &str, &str),
    FAct: Fn(&AppState, &str, &str, &str, &str, &str, Value),
    FReason: Fn(&AppState, &str, &str, &ReasoningActivity),
    FSeal: Fn(&AppState, &str, &str, &SealedSegment),
{
    let turn_id = streams.turn_of(child_thread_id).to_string();
    let stream = streams.stream(child_thread_id);
    match method {
        "item/agentMessage/delta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str) {
                stream.streamed_text = true;
                stream.push_text(
                    state,
                    &turn_id,
                    params.get("itemId").and_then(Value::as_str),
                    delta,
                    emit_delta,
                    seal,
                );
            }
        }
        "item/reasoning/summaryTextDelta" => {
            let Some(delta) = params.get("delta").and_then(Value::as_str) else {
                return;
            };
            let item_id = params.get("itemId").and_then(Value::as_str).unwrap_or("");
            let part = params
                .get("summaryIndex")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let mut chunk = String::new();
            match stream.current_reasoning.clone() {
                Some((current, _)) if current != item_id => {
                    stream.settle_reasoning(state, &turn_id, emit_reasoning);
                }
                Some((_, current_part)) if current_part != part => chunk.push_str("\n\n"),
                _ => {}
            }
            stream.current_reasoning = Some((item_id.to_string(), part));
            chunk.push_str(delta);
            stream.push_reasoning(state, &turn_id, &chunk, emit_reasoning);
        }
        "item/started" | "item/completed" => {
            let Some(item) = params.get("item") else {
                return;
            };
            let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
            let completed = method == "item/completed";
            match item_type {
                "reasoning" if completed => {
                    if stream.current_reasoning.is_none() {
                        let summary = item
                            .get("summary")
                            .and_then(Value::as_array)
                            .map(|parts| {
                                parts
                                    .iter()
                                    .filter_map(|p| {
                                        p.as_str().or_else(|| p.get("text").and_then(Value::as_str))
                                    })
                                    .map(str::trim)
                                    .filter(|p| !p.is_empty())
                                    .collect::<Vec<_>>()
                                    .join("\n\n")
                            })
                            .unwrap_or_default();
                        if !summary.is_empty() {
                            stream.push_reasoning(state, &turn_id, &summary, emit_reasoning);
                        }
                    }
                    stream.settle_reasoning(state, &turn_id, emit_reasoning);
                    stream.mark_break();
                }
                "reasoning" => {}
                "agentMessage" | "agent_message" if completed => {
                    // Without streamed deltas the completed item is the only copy.
                    let item_id = item.get("id").and_then(Value::as_str);
                    let streamed_this_item =
                        stream.current_text_item.as_deref() == item_id && item_id.is_some();
                    if !streamed_this_item {
                        if let Some(text) = item.get("text").and_then(Value::as_str) {
                            stream.push_text(state, &turn_id, item_id, text, emit_delta, seal);
                        }
                    }
                    stream.seal_text(state, &turn_id, seal);
                }
                "userMessage" | "user_message" if completed => {
                    if let Some(text) = codex_user_message_text(item) {
                        let key =
                            trimmed(item.get("id")).unwrap_or_else(|| Uuid::new_v4().to_string());
                        subagents.record_brief(state, child_thread_id, &key, &text);
                    }
                }
                _ => {
                    if !completed {
                        stream.settle_reasoning(state, &turn_id, emit_reasoning);
                    }
                    if let Some(row) = crate::tool_rows::codex_row(completed, params) {
                        stream.mark_break();
                        emit_act(
                            state,
                            child_thread_id,
                            &turn_id,
                            "tool",
                            row.kind,
                            &row.summary,
                            row.payload,
                        );
                    }
                }
            }
        }
        "thread/tokenUsage/updated" => {
            if let Some(payload) = crate::token_usage::codex_context_window(params, None) {
                emit_act(
                    state,
                    child_thread_id,
                    &turn_id,
                    "info",
                    "context-window.updated",
                    "Context usage updated",
                    payload,
                );
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Claude stream-json subagents
// ---------------------------------------------------------------------------

fn claude_worker_effort(subagent_type: &str) -> Option<&'static str> {
    ["low", "medium", "high", "xhigh"]
        .into_iter()
        .find(|tier| subagent_type == format!("worker-{tier}"))
}

/// Whether a Claude tool launches a subagent.
pub(crate) fn is_claude_subagent_tool(tool_name: &str) -> bool {
    matches!(tool_name, "Task" | "Agent")
}

/// Receiver data of a Claude `Task`/`Agent` call: the subagent's conversation is keyed by the
/// call's `tool_use_id`, titled from its `name`/`description`, typed by `subagent_type`.
pub(crate) fn claude_subagent_receiver_data(tool_use_id: &str, input: &Value) -> Value {
    let text = |key: &str| {
        input
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let subagent_type = input.get("subagent_type").and_then(Value::as_str);
    let effort = text("effort").map(ToString::to_string).or_else(|| {
        subagent_type
            .and_then(claude_worker_effort)
            .map(ToString::to_string)
    });
    let nickname = text("name").or_else(|| text("description"));
    let mut data = json!({ "receiverThreadId": tool_use_id });
    if let Some(kind) = subagent_type {
        data["agentType"] = json!(kind);
    }
    if let Some(nickname) = nickname {
        data["nickname"] = json!(nickname);
    }
    if let Some(prompt) = input.get("prompt").and_then(Value::as_str) {
        data["prompt"] = json!(prompt);
    }
    if let Some(model) = input.get("model").and_then(Value::as_str) {
        data["model"] = json!(model);
    }
    if let Some(effort) = effort {
        data["effort"] = json!(effort);
    }
    if input.get("run_in_background").and_then(Value::as_bool) == Some(true) {
        data["background"] = json!(true);
    }
    data
}

/// The subagent conversation a Claude stream-json line belongs to (`parent_tool_use_id`).
pub(crate) fn claude_parent_tool_use_id(line: &Value) -> Option<&str> {
    let kind = line.get("type").and_then(Value::as_str)?;
    if !matches!(kind, "assistant" | "user" | "stream_event") {
        return None;
    }
    line.get("parent_tool_use_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Which call launched each Claude subagent. `SendMessage` resumes an agent under a call of its
/// own; its work still belongs to the child thread of the call that launched it.
#[derive(Clone, Default)]
pub(crate) struct ClaudeAgentIds {
    launched_by: HashMap<String, String>,
    /// The call that resumed an agent last, with the one that launched it.
    resumed_by: HashMap<String, String>,
}

impl ClaudeAgentIds {
    /// Names the launching call in a line, whichever call the agent runs under now. `tool` is
    /// the tool of the call the line names. `launched` looks up the call that launched a task in
    /// an earlier server process. Returns `false` for news of a run that is over.
    pub(crate) fn rewrite(
        &mut self,
        line: &mut Value,
        tool: Option<&str>,
        launched: impl FnOnce(&str) -> Option<String>,
    ) -> bool {
        let field = if line["type"] == "system" {
            "tool_use_id"
        } else {
            "parent_tool_use_id"
        };
        let Some(call) = line[field].as_str().map(str::to_string) else {
            return true;
        };
        let task = line["task_id"].as_str().map(str::to_string);
        if let (Some(task), true) = (&task, line["subtype"] == "task_started") {
            let agent = !line["subagent_type"].is_null() || line["task_type"] == "local_agent";
            let known = self.launched_by.get(task).cloned();
            let owner = match known {
                Some(known) => known,
                None if agent && tool == Some("SendMessage") => {
                    launched(task).unwrap_or_else(|| format!("task:{task}"))
                }
                None if agent => call.clone(),
                None => return true,
            };
            self.resumed_by.retain(|_, launched| *launched != owner);
            if owner != call {
                self.resumed_by.insert(call.clone(), owner.clone());
            }
            self.launched_by.insert(task.clone(), owner);
        }
        let owner = self.resumed_by.get(&call).cloned().unwrap_or(call);
        let known = task.and_then(|task| self.launched_by.get(&task));
        if known.is_some_and(|known| *known != owner) {
            return false;
        }
        line[field] = json!(owner);
        true
    }

    /// The call an agent runs under now.
    pub(crate) fn current_call<'a>(&'a self, launched: &'a str) -> &'a str {
        let mut resumed = self.resumed_by.iter();
        resumed.find(|(_, owner)| *owner == launched).map_or(launched, |(call, _)| call)
    }
}

/// Materializes the subagent a main-conversation `Task`/`Agent` call launches.
pub(crate) fn handle_claude_tool_use(
    state: &AppState,
    subagents: &mut NativeSubagentMaterializer,
    block: &Value,
    launched_from_tool_use_id: Option<&str>,
) {
    let tool_name = block.get("name").and_then(Value::as_str).unwrap_or("");
    let Some(tool_use_id) = block.get("id").and_then(Value::as_str) else {
        return;
    };
    if !is_claude_subagent_tool(tool_name) {
        return;
    }
    let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
    let data = claude_subagent_receiver_data(tool_use_id, &input);
    let parent = subagents.parent_thread_id().to_string();
    subagents.handle_collab_item(
        state,
        &data,
        launched_from_tool_use_id,
        launched_from_tool_use_id.map(|_| parent.as_str()),
    );
    let turn_id = subagents.source_turn_id.clone();
    subagents.begin(state, tool_use_id, &turn_id);
}

/// Ends a Claude subagent, and with it those it was waiting for.
#[allow(clippy::too_many_arguments)]
pub(crate) fn end_claude_subagent<FAct, FReason, FSeal>(
    state: &AppState,
    subagents: &mut NativeSubagentMaterializer,
    streams: &mut ChildConversationStreams,
    tool_use_id: &str,
    status: &str,
    emit_act: &FAct,
    emit_reasoning: &FReason,
    seal: &FSeal,
) where
    FAct: Fn(&AppState, &str, &str, &str, &str, &str, Value),
    FReason: Fn(&AppState, &str, &str, &ReasoningActivity),
    FSeal: Fn(&AppState, &str, &str, &SealedSegment),
{
    let mut ends = vec![(tool_use_id.to_string(), status)];
    while let Some((id, status)) = ends.pop() {
        let child = subagents.child_thread_id(&id);
        let finished = status == "completed";
        let waited_for =
            streams.end_child(state, &child, finished, seal, emit_reasoning, emit_act);
        subagents.settle(state, &id, status, None);
        ends.extend(waited_for.into_iter().map(|id| (id, "stopped")));
    }
}

/// How the subagent behind a call ended, when `done` is the call's result and says so. The call
/// of a background subagent has its result at once and says nothing about it.
pub(crate) fn claude_subagent_result(
    done: &crate::tool_rows::ClaudeResult,
    block: &Value,
) -> Option<&'static str> {
    let ends = is_claude_subagent_tool(&done.tool) && !done.background;
    ends.then_some(if block["is_error"] == true { "failed" } else { "completed" })
}

/// How the summary starts that Claude gives itself in place of a conversation it compacted.
const COMPACTION_SUMMARY: &str = "This session is being continued from a previous conversation";

/// Text a subagent conversation received as a user turn: its brief, or a later message.
fn claude_user_message_text(line: &Value) -> Option<String> {
    let content = line.pointer("/message/content")?;
    if let Some(text) = content.as_str() {
        return Some(text.trim().to_string()).filter(|t| !t.is_empty());
    }
    let texts: Vec<&str> = content
        .as_array()?
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect();
    Some(texts.join("\n\n").trim().to_string()).filter(|t| !t.is_empty())
}

/// Writes one stream-json line of a Claude subagent conversation (`parent_tool_use_id` =
/// `tool_use_id`) to its child thread.
#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_claude_child_line<FDelta, FAct, FReason, FSeal>(
    state: &AppState,
    subagents: &mut NativeSubagentMaterializer,
    streams: &mut ChildConversationStreams,
    tool_use_id: &str,
    line: &Value,
    emit_delta: &FDelta,
    emit_act: &FAct,
    emit_reasoning: &FReason,
    seal: &FSeal,
) where
    FDelta: Fn(&AppState, &str, &str, &str, &str, &str, &str),
    FAct: Fn(&AppState, &str, &str, &str, &str, &str, Value),
    FReason: Fn(&AppState, &str, &str, &ReasoningActivity),
    FSeal: Fn(&AppState, &str, &str, &SealedSegment),
{
    let Some(child_thread_id) = subagents.ensure_child(state, tool_use_id, None, None) else {
        return;
    };
    let turn_id = streams.turn_of(&child_thread_id).to_string();
    match line.get("type").and_then(Value::as_str).unwrap_or("") {
        "stream_event" => {
            let stream = streams.stream(&child_thread_id);
            let event = line.get("event");
            let event_type = event
                .and_then(|e| e.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if matches!(event_type, "content_block_start" | "content_block_stop") {
                stream.settle_reasoning(state, &turn_id, emit_reasoning);
            }
            if event_type == "content_block_start"
                && event
                    .and_then(|e| e.pointer("/content_block/type"))
                    .and_then(Value::as_str)
                    == Some("text")
            {
                stream.mark_break();
            }
            if event_type == "content_block_delta" {
                let delta = event.and_then(|e| e.get("delta"));
                match delta.and_then(|d| d.get("type")).and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(text) =
                            delta.and_then(|d| d.get("text")).and_then(Value::as_str)
                        {
                            stream.streamed_text = true;
                            stream.push_text(state, &turn_id, None, text, emit_delta, seal);
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(text) = delta
                            .and_then(|d| d.get("thinking"))
                            .and_then(Value::as_str)
                            .filter(|t| !t.is_empty())
                        {
                            stream.thinking_streamed = true;
                            stream.push_reasoning(state, &turn_id, text, emit_reasoning);
                        }
                    }
                    _ => {}
                }
            }
        }
        "assistant" => {
            let Some(blocks) = line.pointer("/message/content").and_then(Value::as_array) else {
                return;
            };
            for block in blocks {
                let stream = streams.stream(&child_thread_id);
                match block.get("type").and_then(Value::as_str).unwrap_or("") {
                    "thinking" if !stream.thinking_streamed => {
                        if let Some(text) = block.get("thinking").and_then(Value::as_str) {
                            // Without partial deltas the snapshot is the only copy.
                            stream.settle_reasoning(state, &turn_id, emit_reasoning);
                            let _ = stream.reasoning.push(
                                text,
                                &now_iso_millis(),
                                std::time::Instant::now(),
                            );
                            stream.mark_break();
                            stream.settle_reasoning(state, &turn_id, emit_reasoning);
                        }
                    }
                    "tool_use" => {
                        stream.mark_break();
                        if let Some(row) = stream.calls.started(block) {
                            emit_act(
                                state,
                                &child_thread_id,
                                &turn_id,
                                "tool",
                                row.kind,
                                &row.summary,
                                row.payload,
                            );
                        }
                        // A subagent launching its own subagent: the nested child hangs off
                        // the main thread with this child as its source.
                        handle_claude_tool_use(state, subagents, block, Some(tool_use_id));
                    }
                    "text" if !stream.streamed_text => {
                        if let Some(text) = block.get("text").and_then(Value::as_str) {
                            if !text.is_empty() && !stream.accumulated.ends_with(text) {
                                stream.mark_break();
                                stream.push_text(state, &turn_id, None, text, emit_delta, seal);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        "user" => {
            let text = claude_user_message_text(line);
            let compacted = line["isSynthetic"] == true
                && text.as_ref().is_some_and(|text| text.starts_with(COMPACTION_SUMMARY));
            if compacted {
                let stream = streams.stream(&child_thread_id);
                stream.settle_reasoning(state, &turn_id, emit_reasoning);
                stream.mark_break();
                let row = crate::claude_notices::compacted(json!({ "state": "compacted" }));
                let (tone, kind) = (row.tone, row.kind);
                // Nobody but Claude itself compacts a subagent, so the row does not say "manually".
                let summary = "Context compacted";
                emit_act(state, &child_thread_id, &turn_id, tone, kind, summary, row.payload);
            } else if let Some(text) = text {
                let key = trimmed(line.get("uuid")).unwrap_or_else(|| Uuid::new_v4().to_string());
                subagents.record_brief(state, &child_thread_id, &key, &text);
            }
            let Some(blocks) = line.pointer("/message/content").and_then(Value::as_array) else {
                return;
            };
            for block in blocks {
                if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                    continue;
                }
                let stream = streams.stream(&child_thread_id);
                stream.mark_break();
                let done = stream.calls.finished(block, &line["tool_use_result"]);
                let ended = done.as_ref().and_then(|done| claude_subagent_result(done, block));
                if let (Some(status), Some(id)) = (ended, block["tool_use_id"].as_str()) {
                    end_claude_subagent(
                        state,
                        subagents,
                        streams,
                        id,
                        status,
                        emit_act,
                        emit_reasoning,
                        seal,
                    );
                }
                if let Some(row) = done.and_then(|done| done.row) {
                    emit_act(
                    state,
                    &child_thread_id,
                    &turn_id,
                    "tool",
                    row.kind,
                    &row.summary,
                    row.payload,
                );
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    const PARENT: &str = "t-parent";
    const TURN: &str = "turn-1";

    fn seed_parent(state: &AppState) {
        let now = now_iso_millis();
        let db = state.db.as_ref().unwrap().lock().unwrap();
        db.upsert_thread(
            PARENT,
            "p-1",
            "Parent",
            r#"{"provider":"codex","model":"gpt-5.4"}"#,
            "approval-required",
            "default",
            Some("feature/x"),
            None,
            "local",
            &now,
            &now,
        )
        .expect("seed parent");
    }

    fn shell(state: &AppState, thread_id: &str) -> Option<Value> {
        let db = state.db.as_ref().unwrap().lock().unwrap();
        db.get_thread_shell_json(thread_id).unwrap()
    }

    fn events(state: &AppState, stream: &str, event_type: &str) -> Vec<Value> {
        let db = state.db.as_ref().unwrap().lock().unwrap();
        db.list_orchestration_events_by_stream("thread", stream)
            .unwrap()
            .into_iter()
            .filter(|e| e.event_type == event_type)
            .map(|e| serde_json::from_str(&e.payload_json).unwrap())
            .collect()
    }

    fn messages(state: &AppState, thread_id: &str) -> Vec<Value> {
        let db = state.db.as_ref().unwrap().lock().unwrap();
        db.list_thread_messages_json(thread_id).unwrap()
    }

    fn activities(state: &AppState, thread_id: &str) -> Vec<Value> {
        let db = state.db.as_ref().unwrap().lock().unwrap();
        db.list_thread_activities_json(thread_id).unwrap()
    }

    fn children(state: &AppState) -> Vec<String> {
        let db = state.db.as_ref().unwrap().lock().unwrap();
        db.list_child_thread_ids_by_parent(PARENT, Some(TURN))
            .unwrap()
    }

    fn spawn_item(receivers: &[&str]) -> Value {
        json!({
            "type": "collabAgentToolCall",
            "id": "call-1",
            "tool": "spawnAgent",
            "status": "completed",
            "receiverThreadIds": receivers,
        })
    }

    #[test]
    fn decodes_codex_and_claude_identities_and_titles() {
        let item = json!({
            "type": "collabAgentToolCall",
            "receiverThreadIds": ["c-1", "c-2"],
            "receiverAgents": [
                { "threadId": "c-1", "agentNickname": "Scout", "agentRole": "explorer", "model": "gpt-5.4-mini" },
                { "agentNickname": "Builder", "agentRole": "worker-high", "requestedModel": "gpt-5.4" }
            ],
            "agentsStates": { "c-3": { "status": "running" } }
        });
        assert_eq!(
            collect_subagent_provider_thread_ids(&item),
            vec!["c-1", "c-2", "c-3"]
        );
        let scout = subagent_identity_for(&item, "c-1").unwrap();
        assert_eq!(scout.nickname.as_deref(), Some("Scout"));
        assert_eq!(scout.role.as_deref(), Some("explorer"));
        assert_eq!(scout.model.as_deref(), Some("gpt-5.4-mini"));
        assert_eq!(scout.model_is_requested_hint, None);
        let builder = subagent_identity_for(&item, "c-2").unwrap();
        assert_eq!(builder.role, None, "worker tiers are not roles");
        assert_eq!(builder.model_is_requested_hint, Some(true));
        assert_eq!(
            subagent_identity_for(&item, "c-3")
                .unwrap()
                .status
                .as_deref(),
            Some("running")
        );

        let claude = claude_subagent_receiver_data(
            "toolu_1",
            &json!({
                "description": "Count lines",
                "prompt": "Count the lines of calc.py with wc and report the exact number back to me please",
                "subagent_type": "worker-medium",
            }),
        );
        let identity = subagent_identity_for(&claude, "toolu_1").unwrap();
        assert_eq!(identity.nickname.as_deref(), Some("Count lines"));
        assert_eq!(identity.role, None);
        assert_eq!(identity.effort.as_deref(), Some("medium"));

        assert_eq!(
            subagent_thread_title(Some("Scout"), Some("explorer"), None),
            "Scout [explorer]"
        );
        assert_eq!(
            subagent_thread_title(
                None,
                None,
                Some("\n  Count the lines of calc.py with wc and report the exact number back to me please")
            ),
            "Count the lines of calc.py with wc and report the exact num…"
        );
        assert_eq!(
            subagent_thread_title(None, Some("review"), None),
            "Subagent [review]"
        );
        assert_eq!(subagent_thread_title(None, None, None), "Subagent");
        assert!(is_placeholder_subagent_title("Subagent 019a"));
        assert!(!is_placeholder_subagent_title("Subagent for docs"));
    }

    #[test]
    fn creates_child_thread_with_lineage_and_is_idempotent() {
        let state = AppState::with_db(None, None);
        seed_parent(&state);
        let mut subagents = NativeSubagentMaterializer::new(PARENT, TURN);
        let item = json!({
            "type": "collabAgentToolCall",
            "receiverThreadIds": ["c-1"],
            "receiverAgents": [{ "threadId": "c-1", "agentId": "a-1", "agentNickname": "Scout", "agentRole": "explorer", "model": "gpt-5.4-mini" }],
        });
        let created = subagents.handle_collab_item(&state, &item, Some("root"), None);
        let child = format!("subagent:{PARENT}:c-1");
        assert_eq!(created, vec![child.clone()]);

        let row = shell(&state, &child).expect("child thread");
        assert_eq!(row["parentThreadId"], PARENT);
        assert_eq!(row["creationSource"], NATIVE_CHILD_CREATION_SOURCE);
        assert_eq!(row["sourceThreadId"], PARENT);
        assert_eq!(row["sourceTurnId"], TURN);
        assert_eq!(row["title"], "Scout [explorer]");
        assert_eq!(row["subagentAgentId"], "a-1");
        assert_eq!(row["subagentNickname"], "Scout");
        assert_eq!(row["subagentRole"], "explorer");
        assert_eq!(row["modelSelection"]["model"], "gpt-5.4-mini");
        assert_eq!(row["modelSelection"]["provider"], "codex");
        assert_eq!(row["branch"], "feature/x");

        let created_events = events(&state, &child, "thread.created");
        assert_eq!(created_events.len(), 1);
        let payload = &created_events[0];
        for (key, value) in [
            ("parentThreadId", json!(PARENT)),
            ("creationSource", json!("provider_native")),
            ("sourceThreadId", json!(PARENT)),
            ("sourceTurnId", json!(TURN)),
            ("subagentAgentId", json!("a-1")),
            ("subagentNickname", json!("Scout")),
            ("subagentRole", json!("explorer")),
        ] {
            assert_eq!(payload[key], value, "thread.created {key}");
        }

        // A re-reported spawn, in this turn runner or a fresh one, changes nothing.
        subagents.handle_collab_item(&state, &item, Some("root"), None);
        let mut replay = NativeSubagentMaterializer::new(PARENT, TURN);
        replay.handle_collab_item(&state, &item, Some("root"), None);
        assert_eq!(events(&state, &child, "thread.created").len(), 1);
        assert!(events(&state, &child, "thread.meta-updated").is_empty());
        assert_eq!(children(&state), vec![child]);
    }

    #[test]
    fn caps_children_per_turn_with_one_notice() {
        let state = AppState::with_db(None, None);
        seed_parent(&state);
        let mut subagents = NativeSubagentMaterializer::new(PARENT, TURN);
        let ids: Vec<String> = (0..22).map(|i| format!("c-{i:02}")).collect();
        let first: Vec<&str> = ids[..12].iter().map(String::as_str).collect();
        let rest: Vec<&str> = ids[12..].iter().map(String::as_str).collect();
        subagents.handle_collab_item(&state, &spawn_item(&first), None, None);
        let created = subagents.handle_collab_item(&state, &spawn_item(&rest), None, None);
        assert_eq!(created.len(), MAX_NATIVE_CHILDREN_PER_PARENT_TURN - 12);
        assert_eq!(children(&state).len(), MAX_NATIVE_CHILDREN_PER_PARENT_TURN);
        // Events from a capped child are dropped, and an admitted child still routes.
        assert_eq!(subagents.ensure_child(&state, "c-21", None, None), None);
        assert!(subagents.ensure_child(&state, "c-00", None, None).is_some());

        // A fresh runner for the same turn counts the persisted children and repeats no notice.
        let mut replay = NativeSubagentMaterializer::new(PARENT, TURN);
        assert_eq!(replay.ensure_child(&state, "c-99", None, None), None);

        let notices: Vec<Value> = activities(&state, PARENT)
            .into_iter()
            .filter(|a| a["kind"] == "subagent.materialization.capped")
            .collect();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0]["tone"], "error");
        assert_eq!(notices[0]["turnId"], TURN);
        assert_eq!(notices[0]["payload"]["cap"], 20);
        assert_eq!(events(&state, PARENT, "thread.activity-appended").len(), 1);
    }

    #[test]
    fn deleted_child_stays_deleted_and_launcher_is_not_a_receiver() {
        let state = AppState::with_db(None, None);
        seed_parent(&state);
        let mut subagents = NativeSubagentMaterializer::new(PARENT, TURN);
        let child = subagents
            .ensure_child(&state, "c-1", None, None)
            .expect("child");
        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .soft_delete_thread(&child)
            .unwrap();
        assert_eq!(subagents.ensure_child(&state, "c-1", None, None), None);
        assert!(shell(&state, &child).is_none());

        // A child spawning a grandchild: the nested child records the spawning child as its
        // source, and the root conversation named as a receiver is skipped.
        let nested = spawn_item(&["root", "c-2"]);
        let created = subagents.handle_collab_item(&state, &nested, Some("c-1"), Some("root"));
        let grandchild = format!("subagent:{PARENT}:c-2");
        assert_eq!(created, vec![grandchild.clone()]);
        let row = shell(&state, &grandchild).unwrap();
        assert_eq!(row["parentThreadId"], PARENT);
        assert_eq!(row["sourceThreadId"], child);
    }

    #[test]
    fn placeholder_title_upgrades_and_brief_is_recorded_once() {
        let state = AppState::with_db(None, None);
        seed_parent(&state);
        let mut subagents = NativeSubagentMaterializer::new(PARENT, TURN);
        let child = subagents.ensure_child(&state, "c-1", None, None).unwrap();
        assert_eq!(shell(&state, &child).unwrap()["title"], "Subagent");
        let identity = SubagentIdentity {
            prompt: Some("Audit the parser".into()),
            ..SubagentIdentity::default()
        };
        subagents.ensure_child(&state, "c-1", Some(&identity), None);
        assert_eq!(shell(&state, &child).unwrap()["title"], "Audit the parser");
        // A later prompt never replaces a real title.
        let other = SubagentIdentity {
            prompt: Some("Something else".into()),
            ..SubagentIdentity::default()
        };
        subagents.ensure_child(&state, "c-1", Some(&other), None);
        assert_eq!(shell(&state, &child).unwrap()["title"], "Audit the parser");
        // A nickname always wins.
        let named = SubagentIdentity {
            nickname: Some("Scout".into()),
            ..SubagentIdentity::default()
        };
        subagents.ensure_child(&state, "c-1", Some(&named), None);
        let row = shell(&state, &child).unwrap();
        assert_eq!(row["title"], "Scout");
        assert_eq!(row["subagentNickname"], "Scout");
        assert_eq!(events(&state, &child, "thread.meta-updated").len(), 2);

        subagents.record_brief(&state, &child, "item-1", "  Audit the parser  ");
        subagents.record_brief(&state, &child, "item-1", "Audit the parser");
        let briefs = messages(&state, &child);
        assert_eq!(briefs.len(), 1);
        assert_eq!(briefs[0]["role"], "user");
        assert_eq!(briefs[0]["text"], "Audit the parser");
        assert_eq!(briefs[0]["id"], format!("subagent-brief:{child}:item-1"));
        assert!(messages(&state, PARENT).is_empty());
    }

    type Recorded = RefCell<Vec<(String, String)>>;

    fn recorders() -> (Recorded, Recorded, Recorded, Recorded) {
        (
            RefCell::new(Vec::new()),
            RefCell::new(Vec::new()),
            RefCell::new(Vec::new()),
            RefCell::new(Vec::new()),
        )
    }

    #[test]
    fn codex_child_conversation_routes_to_child_thread() {
        let state = AppState::with_db(None, None);
        seed_parent(&state);
        let mut subagents = NativeSubagentMaterializer::new(PARENT, TURN);
        let mut streams = ChildConversationStreams::new(TURN);
        let mut router = CodexConversationRouter::default();
        router.set_root("root");
        let (deltas, acts, reasons, seals) = recorders();
        let emit_delta =
            |_: &AppState, thread: &str, _: &str, _: &str, _: &str, delta: &str, _: &str| {
                deltas
                    .borrow_mut()
                    .push((thread.to_string(), delta.to_string()));
            };
        let emit_act =
            |_: &AppState, thread: &str, _: &str, _: &str, kind: &str, _: &str, _: Value| {
                acts.borrow_mut()
                    .push((thread.to_string(), kind.to_string()));
            };
        let emit_reason = |_: &AppState, thread: &str, _: &str, row: &ReasoningActivity| {
            reasons
                .borrow_mut()
                .push((thread.to_string(), row.payload["status"].to_string()));
        };
        let seal = |_: &AppState, thread: &str, _: &str, sealed: &SealedSegment| {
            seals
                .borrow_mut()
                .push((thread.to_string(), sealed.text.clone()));
        };
        let child = format!("subagent:{PARENT}:c-1");
        let mut feed = |method: &str, params: Value| {
            let target = router.route(&state, &mut subagents, method, &params, true);
            if let CodexNotificationTarget::Child { thread_id, .. } = &target {
                handle_codex_child_notification(
                    &state,
                    &subagents,
                    &mut streams,
                    thread_id,
                    method,
                    &params,
                    &emit_delta,
                    &emit_act,
                    &emit_reason,
                    &seal,
                );
            }
            if let CodexNotificationTarget::Lifecycle { provider_thread_id } = &target {
                handle_codex_child_lifecycle(
                    &state,
                    &mut subagents,
                    &mut streams,
                    provider_thread_id,
                    method,
                    &params,
                    &emit_act,
                    &emit_reason,
                    &seal,
                );
            }
            target
        };
        let shown = |thread: &str| {
            let row = shell(&state, thread).unwrap();
            let text = |value: &Value| value.as_str().unwrap_or("none").to_string();
            (
                text(&row["session"]["status"]),
                text(&row["latestTurn"]["state"]),
            )
        };
        let pair = |session: &str, turn: &str| (session.to_string(), turn.to_string());

        // The root spawns a child through a v2 subAgentActivity item.
        let spawn = feed(
            "item/completed",
            json!({ "threadId": "root", "item": { "type": "subAgentActivity", "id": "sa-1", "kind": "started", "agentThreadId": "c-1", "agentPath": "/root/scout", "model": "gpt-5.4-mini" } }),
        );
        assert_eq!(spawn, CodexNotificationTarget::Parent);
        assert_eq!(shell(&state, &child).unwrap()["title"], "scout");

        // The child's lifecycle is its own, and never reaches the parent turn.
        let lifecycle = CodexNotificationTarget::Lifecycle {
            provider_thread_id: "c-1".into(),
        };
        assert_eq!(shown(&child), pair("none", "none"));
        for (status, session, turn) in [
            ("failed", "error", "error"),
            ("interrupted", "interrupted", "interrupted"),
            ("completed", "ready", "completed"),
        ] {
            let started = feed("turn/started", json!({ "threadId": "c-1" }));
            assert_eq!(started, lifecycle);
            assert_eq!(shown(&child), pair("running", "running"));
            let ended = json!({ "threadId": "c-1", "turn": { "status": status } });
            assert_eq!(feed("turn/completed", ended), lifecycle);
            assert_eq!(shown(&child), pair(session, turn), "{status}");
        }
        assert_eq!(shown(PARENT).0, "none");
        feed("turn/started", json!({ "threadId": "c-1" }));

        feed(
            "item/completed",
            json!({ "threadId": "c-1", "item": { "type": "userMessage", "id": "u-1", "content": [{ "type": "text", "text": "Scout the repo" }] } }),
        );
        feed(
            "item/reasoning/summaryTextDelta",
            json!({ "threadId": "c-1", "itemId": "r-1", "delta": "Looking" }),
        );
        feed(
            "item/started",
            json!({ "threadId": "c-1", "item": { "type": "commandExecution", "id": "cmd-1", "command": "ls" } }),
        );
        feed(
            "item/agentMessage/delta",
            json!({ "threadId": "c-1", "itemId": "m-1", "delta": "Found " }),
        );
        feed(
            "item/agentMessage/delta",
            json!({ "threadId": "c-1", "itemId": "m-1", "delta": "3 files" }),
        );
        feed(
            "item/completed",
            json!({ "threadId": "c-1", "item": { "type": "agentMessage", "id": "m-1", "text": "Found 3 files" } }),
        );
        // An unknown conversation during the running turn is a child of the root.
        let stray = feed(
            "item/agentMessage/delta",
            json!({ "threadId": "c-9", "itemId": "m-9", "delta": "hi" }),
        );
        assert!(matches!(stray, CodexNotificationTarget::Child { .. }));
        // The root's own events stay on the parent.
        assert_eq!(
            feed(
                "item/agentMessage/delta",
                json!({ "threadId": "root", "itemId": "m-0", "delta": "ok" })
            ),
            CodexNotificationTarget::Parent
        );

        assert_eq!(
            deltas
                .borrow()
                .iter()
                .filter(|(t, _)| *t == child)
                .map(|(_, d)| d.as_str())
                .collect::<String>(),
            "Found 3 files"
        );
        assert_eq!(
            seals.borrow().as_slice(),
            &[(child.clone(), "Found 3 files".to_string())]
        );
        assert!(acts
            .borrow()
            .contains(&(child.clone(), "tool.started".to_string())));
        assert!(reasons
            .borrow()
            .iter()
            .any(|(t, s)| *t == child && s == "\"completed\""));
        let child_messages = messages(&state, &child);
        assert_eq!(child_messages.len(), 1, "brief written by the materializer");
        assert_eq!(child_messages[0]["text"], "Scout the repo");
    }

    #[test]
    fn a_subagent_runs_until_it_ends_and_starts_anew_when_resumed() {
        let state = AppState::with_db(None, None);
        seed_parent(&state);
        let mut subagents = NativeSubagentMaterializer::new(PARENT, TURN);
        let child = subagents.ensure_child(&state, "a", None, None).unwrap();
        subagents.ensure_child(&state, "b", None, None).unwrap();
        let session = |thread: &str| shell(&state, thread).unwrap()["session"].clone();
        // One without a thread changes nothing.
        subagents.begin(&state, "gone", TURN);
        assert!(!subagents.is_working("gone"));

        subagents.begin(&state, "a", TURN);
        subagents.begin(&state, "a", TURN);
        subagents.begin(&state, "b", TURN);
        assert_eq!(session(&child)["status"], "running");
        assert_eq!(session(&child)["activeTurnId"], TURN);
        assert_eq!(events(&state, &child, "thread.session-set").len(), 1);

        subagents.settle(&state, "a", "failed", Some("no quota"));
        subagents.settle(&state, "a", "completed", None);
        assert_eq!(session(&child)["status"], "error");
        assert_eq!(session(&child)["lastError"], "no quota");
        assert!(session(&child)["activeTurnId"].is_null());
        assert!(shell(&state, &child).unwrap()["latestTurn"]["completedAt"].is_string());

        // Resumed in the same turn.
        subagents.begin(&state, "a", TURN);
        let row = shell(&state, &child).unwrap();
        assert_eq!(row["latestTurn"]["state"], "running");
        assert!(row["latestTurn"]["completedAt"].is_null());
        assert!(row["session"]["lastError"].is_null());

        subagents.settle_all(&state, "stopped");
        for id in ["a", "b"] {
            let row = shell(&state, &subagents.child_thread_id(id)).unwrap();
            assert_eq!(row["session"]["status"], "interrupted");
            assert_eq!(row["latestTurn"]["state"], "interrupted");
        }
    }

    #[test]
    fn a_resumed_claude_agent_keeps_its_launching_call() {
        let mut ids = ClaudeAgentIds::default();
        let started = |call: &str| {
            json!({ "type": "system", "subtype": "task_started", "task_id": "t",
                "subagent_type": "Explore", "tool_use_id": call })
        };
        let mut rewritten = |mut line: Value, tool: Option<&str>| {
            ids.rewrite(&mut line, tool, |_| None).then_some(line)
        };
        let done = |call: &str| {
            json!({ "type": "system", "subtype": "task_notification", "task_id": "t",
                "tool_use_id": call })
        };
        assert_eq!(rewritten(started("a"), Some("Agent")), Some(started("a")));
        assert_eq!(rewritten(started("b"), Some("SendMessage")), Some(started("a")));
        let line = rewritten(json!({ "type": "user", "parent_tool_use_id": "b" }), None);
        assert_eq!(line.unwrap()["parent_tool_use_id"], "a");
        assert_eq!(rewritten(started("c"), Some("SendMessage")), Some(started("a")));
        // The run under `b` is over.
        assert_eq!(rewritten(done("b"), None), None);
        assert_eq!(rewritten(done("c"), None), Some(done("a")));
        assert_eq!(ids.current_call("a"), "c");
        let mut ids = ClaudeAgentIds::default();
        let mut line = started("s");
        assert!(ids.rewrite(&mut line, Some("SendMessage"), |_| None));
        assert_eq!(line["tool_use_id"], "task:t");
        // A new server process finds the launching call in the database.
        let mut ids = ClaudeAgentIds::default();
        let mut line = started("s");
        assert!(ids.rewrite(&mut line, Some("SendMessage"), |_| Some("a".into())));
        assert_eq!(line["tool_use_id"], "a");
        assert_eq!(ids.current_call("a"), "s");
    }

    #[test]
    fn claude_parent_tool_use_lines_route_to_child_thread() {
        let state = AppState::with_db(None, None);
        seed_parent(&state);
        let mut subagents = NativeSubagentMaterializer::new(PARENT, TURN);
        let mut streams = ChildConversationStreams::new(TURN);
        let (deltas, acts, reasons, seals) = recorders();
        let emit_delta =
            |_: &AppState, thread: &str, _: &str, _: &str, _: &str, delta: &str, _: &str| {
                deltas
                    .borrow_mut()
                    .push((thread.to_string(), delta.to_string()));
            };
        let emit_act =
            |_: &AppState, thread: &str, _: &str, _: &str, kind: &str, _: &str, _: Value| {
                acts.borrow_mut()
                    .push((thread.to_string(), kind.to_string()));
            };
        let emit_reason = |_: &AppState, thread: &str, _: &str, _: &ReasoningActivity| {
            reasons
                .borrow_mut()
                .push((thread.to_string(), String::new()));
        };
        let seal = |_: &AppState, thread: &str, _: &str, sealed: &SealedSegment| {
            seals
                .borrow_mut()
                .push((thread.to_string(), sealed.text.clone()));
        };

        let task = json!({ "type": "tool_use", "id": "toolu_1", "name": "Task", "input": { "description": "Explore", "prompt": "Map the crate", "subagent_type": "Explore" } });
        handle_claude_tool_use(&state, &mut subagents, &task, None);
        let child = format!("subagent:{PARENT}:toolu_1");
        let row = shell(&state, &child).unwrap();
        assert_eq!(row["title"], "Explore [Explore]");
        assert_eq!(row["subagentRole"], "Explore");

        let lines = [
            json!({ "type": "user", "parent_tool_use_id": "toolu_1", "uuid": "u-1", "message": { "role": "user", "content": [{ "type": "text", "text": "Map the crate" }] } }),
            json!({ "type": "assistant", "parent_tool_use_id": "toolu_1", "message": { "content": [
                { "type": "text", "text": "Reading files." },
                { "type": "tool_use", "id": "toolu_2", "name": "Read", "input": { "file_path": "lib.rs" } },
                { "type": "tool_use", "id": "toolu_3", "name": "Agent", "input": { "name": "Deep", "prompt": "Go deeper" } }
            ] } }),
            json!({ "type": "user", "parent_tool_use_id": "toolu_1", "message": { "content": [{ "type": "tool_result", "tool_use_id": "toolu_2", "content": "..." }] } }),
            // Claude compacts the subagent's conversation. That is no brief.
            json!({ "type": "user", "parent_tool_use_id": "toolu_1", "uuid": "u-2", "isSynthetic": true, "message": { "role": "user", "content": [{ "type": "text", "text": format!("{COMPACTION_SUMMARY} that ran out of context.") }] } }),
        ];
        for line in &lines {
            let tool_use_id = claude_parent_tool_use_id(line).expect("child line");
            handle_claude_child_line(
                &state,
                &mut subagents,
                &mut streams,
                tool_use_id,
                line,
                &emit_delta,
                &emit_act,
                &emit_reason,
                &seal,
            );
        }
        // The nested agent is waited for, so it ends with the one that launched it.
        let nested = format!("subagent:{PARENT}:toolu_3");
        let shown = |thread: &str| {
            let row = shell(&state, thread).unwrap();
            let text = |value: &Value| value.as_str().unwrap_or("none").to_string();
            [
                text(&row["session"]["status"]),
                text(&row["latestTurn"]["state"]),
            ]
        };
        for thread in [&child, &nested] {
            assert_eq!(shown(thread), ["running", "running"]);
        }
        end_claude_subagent(
            &state,
            &mut subagents,
            &mut streams,
            "toolu_1",
            "completed",
            &emit_act,
            &emit_reason,
            &seal,
        );
        assert_eq!(shown(&child), ["ready", "completed"]);
        assert_eq!(shown(&nested), ["interrupted", "interrupted"]);
        streams.flush(&state, true, &seal, &emit_reason, &emit_act);
        assert_eq!(
            claude_parent_tool_use_id(&json!({ "type": "assistant", "message": {} })),
            None
        );

        assert_eq!(
            deltas.borrow().as_slice(),
            &[(child.clone(), "Reading files.".to_string())]
        );
        assert_eq!(
            seals.borrow().as_slice(),
            &[(child.clone(), "Reading files.".to_string())]
        );
        let kinds: Vec<String> = acts
            .borrow()
            .iter()
            .filter(|(t, _)| *t == child)
            .map(|(_, k)| k.clone())
            .collect();
        // The nested agent never answered, so the end of its parent closes it.
        let expected = [
            "tool.started",
            "tool.started",
            "tool.completed",
            "context-compaction",
            "tool.completed",
        ];
        assert_eq!(kinds, expected);
        let briefs = messages(&state, &child);
        assert_eq!(briefs.len(), 1);
        assert_eq!(briefs[0]["text"], "Map the crate");

        let nested_row = shell(&state, &nested).unwrap();
        assert_eq!(nested_row["parentThreadId"], PARENT);
        assert_eq!(nested_row["sourceThreadId"], child);
        assert_eq!(nested_row["title"], "Deep");
    }
}
