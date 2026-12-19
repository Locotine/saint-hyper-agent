-- Frozen TypeScript upgrade path from 5061638e78 apps/server/src/persistence/Migrations.
-- Version headers are parsed by legacy.rs. Row-dependent conversions run in Rust.

-- migration 1 OrchestrationEvents
CREATE TABLE IF NOT EXISTS orchestration_events (
  sequence INTEGER PRIMARY KEY AUTOINCREMENT,
  event_id TEXT NOT NULL UNIQUE,
  aggregate_kind TEXT NOT NULL,
  stream_id TEXT NOT NULL,
  stream_version INTEGER NOT NULL,
  event_type TEXT NOT NULL,
  occurred_at TEXT NOT NULL,
  command_id TEXT,
  causation_event_id TEXT,
  correlation_id TEXT,
  actor_kind TEXT NOT NULL,
  payload_json TEXT NOT NULL,
  metadata_json TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_orch_events_stream_version
ON orchestration_events(aggregate_kind, stream_id, stream_version);
CREATE INDEX IF NOT EXISTS idx_orch_events_stream_sequence
ON orchestration_events(aggregate_kind, stream_id, sequence);
CREATE INDEX IF NOT EXISTS idx_orch_events_command_id
ON orchestration_events(command_id);
CREATE INDEX IF NOT EXISTS idx_orch_events_correlation_id
ON orchestration_events(correlation_id);

-- migration 2 OrchestrationCommandReceipts
CREATE TABLE IF NOT EXISTS orchestration_command_receipts (
  command_id TEXT PRIMARY KEY,
  aggregate_kind TEXT NOT NULL,
  aggregate_id TEXT NOT NULL,
  accepted_at TEXT NOT NULL,
  result_sequence INTEGER NOT NULL,
  status TEXT NOT NULL,
  error TEXT
);
CREATE INDEX IF NOT EXISTS idx_orch_command_receipts_aggregate
ON orchestration_command_receipts(aggregate_kind, aggregate_id);
CREATE INDEX IF NOT EXISTS idx_orch_command_receipts_sequence
ON orchestration_command_receipts(result_sequence);

-- migration 3 CheckpointDiffBlobs
CREATE TABLE IF NOT EXISTS checkpoint_diff_blobs (
  thread_id TEXT NOT NULL,
  from_turn_count INTEGER NOT NULL,
  to_turn_count INTEGER NOT NULL,
  diff TEXT NOT NULL,
  created_at TEXT NOT NULL,
  UNIQUE (thread_id, from_turn_count, to_turn_count)
);
CREATE INDEX IF NOT EXISTS idx_checkpoint_diff_blobs_thread_to_turn
ON checkpoint_diff_blobs(thread_id, to_turn_count);

-- migration 4 ProviderSessionRuntime
CREATE TABLE IF NOT EXISTS provider_session_runtime (
  thread_id TEXT PRIMARY KEY,
  provider_name TEXT NOT NULL,
  adapter_key TEXT NOT NULL,
  runtime_mode TEXT NOT NULL DEFAULT 'full-access',
  status TEXT NOT NULL,
  last_seen_at TEXT NOT NULL,
  resume_cursor_json TEXT,
  runtime_payload_json TEXT
);
CREATE INDEX IF NOT EXISTS idx_provider_session_runtime_status
ON provider_session_runtime(status);
CREATE INDEX IF NOT EXISTS idx_provider_session_runtime_provider
ON provider_session_runtime(provider_name);

-- migration 5 Projections
CREATE TABLE IF NOT EXISTS projection_projects (
  project_id TEXT PRIMARY KEY,
  kind TEXT NOT NULL DEFAULT 'project',
  title TEXT NOT NULL,
  workspace_root TEXT NOT NULL,
  default_model TEXT,
  scripts_json TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  deleted_at TEXT
);
CREATE TABLE IF NOT EXISTS projection_threads (
  thread_id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  title TEXT NOT NULL,
  model TEXT NOT NULL,
  branch TEXT,
  worktree_path TEXT,
  latest_turn_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  deleted_at TEXT
);
CREATE TABLE IF NOT EXISTS projection_thread_messages (
  message_id TEXT PRIMARY KEY,
  thread_id TEXT NOT NULL,
  turn_id TEXT,
  role TEXT NOT NULL,
  text TEXT NOT NULL,
  is_streaming INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS projection_thread_activities (
  activity_id TEXT PRIMARY KEY,
  thread_id TEXT NOT NULL,
  turn_id TEXT,
  tone TEXT NOT NULL,
  kind TEXT NOT NULL,
  summary TEXT NOT NULL,
  payload_json TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS projection_thread_sessions (
  thread_id TEXT PRIMARY KEY,
  status TEXT NOT NULL,
  provider_name TEXT,
  provider_session_id TEXT,
  provider_thread_id TEXT,
  active_turn_id TEXT,
  last_error TEXT,
  updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS projection_turns (
  row_id INTEGER PRIMARY KEY AUTOINCREMENT,
  thread_id TEXT NOT NULL,
  turn_id TEXT,
  pending_message_id TEXT,
  assistant_message_id TEXT,
  state TEXT NOT NULL,
  requested_at TEXT NOT NULL,
  started_at TEXT,
  completed_at TEXT,
  checkpoint_turn_count INTEGER,
  checkpoint_ref TEXT,
  checkpoint_status TEXT,
  checkpoint_files_json TEXT NOT NULL,
  UNIQUE (thread_id, turn_id),
  UNIQUE (thread_id, checkpoint_turn_count)
);
CREATE TABLE IF NOT EXISTS projection_pending_approvals (
  request_id TEXT PRIMARY KEY,
  thread_id TEXT NOT NULL,
  turn_id TEXT,
  status TEXT NOT NULL,
  decision TEXT,
  created_at TEXT NOT NULL,
  resolved_at TEXT
);
CREATE TABLE IF NOT EXISTS projection_state (
  projector TEXT PRIMARY KEY,
  last_applied_sequence INTEGER NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_projection_projects_updated_at
ON projection_projects(updated_at);
CREATE INDEX IF NOT EXISTS idx_projection_threads_project_id
ON projection_threads(project_id);
CREATE INDEX IF NOT EXISTS idx_projection_thread_messages_thread_created
ON projection_thread_messages(thread_id, created_at);
CREATE INDEX IF NOT EXISTS idx_projection_thread_activities_thread_created
ON projection_thread_activities(thread_id, created_at);
CREATE INDEX IF NOT EXISTS idx_projection_thread_sessions_provider_session
ON projection_thread_sessions(provider_session_id);
CREATE INDEX IF NOT EXISTS idx_projection_turns_thread_requested
ON projection_turns(thread_id, requested_at);
CREATE INDEX IF NOT EXISTS idx_projection_turns_thread_checkpoint_completed
ON projection_turns(thread_id, checkpoint_turn_count, completed_at);
CREATE INDEX IF NOT EXISTS idx_projection_pending_approvals_thread_status
ON projection_pending_approvals(thread_id, status);

-- migration 6 ProjectionThreadSessionRuntimeModeColumns
-- add projection_thread_sessions runtime_mode TEXT NOT NULL DEFAULT 'full-access'

UPDATE projection_thread_sessions
SET runtime_mode = 'full-access'
WHERE runtime_mode IS NULL;

-- migration 7 ProjectionThreadMessageAttachments
-- add projection_thread_messages attachments_json TEXT


-- migration 8 ProjectionThreadActivitySequence
-- add projection_thread_activities sequence INTEGER

CREATE INDEX IF NOT EXISTS idx_projection_thread_activities_thread_sequence
ON projection_thread_activities(thread_id, sequence);

-- migration 9 ProviderSessionRuntimeMode

-- migration 10 ProjectionThreadsRuntimeMode
-- add projection_threads runtime_mode TEXT NOT NULL DEFAULT 'full-access'

UPDATE projection_threads
SET runtime_mode = 'full-access'
WHERE runtime_mode IS NULL;

-- migration 11 OrchestrationThreadCreatedRuntimeMode
UPDATE orchestration_events
SET payload_json = json_set(payload_json, '$.runtimeMode', 'full-access')
WHERE event_type = 'thread.created'
  AND json_type(payload_json, '$.runtimeMode') IS NULL;

-- migration 12 ProjectionThreadsInteractionMode
-- add projection_threads interaction_mode TEXT NOT NULL DEFAULT 'default'


-- migration 13 ProjectionThreadProposedPlans
CREATE TABLE IF NOT EXISTS projection_thread_proposed_plans (
  plan_id TEXT PRIMARY KEY,
  thread_id TEXT NOT NULL,
  turn_id TEXT,
  plan_markdown TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_projection_thread_proposed_plans_thread_created
ON projection_thread_proposed_plans(thread_id, created_at);

-- migration 14 ProjectionThreadProposedPlanImplementation
-- add projection_thread_proposed_plans implemented_at TEXT

-- add projection_thread_proposed_plans implementation_thread_id TEXT


-- migration 15 ProjectionTurnsSourceProposedPlan
-- add projection_turns source_proposed_plan_thread_id TEXT

-- add projection_turns source_proposed_plan_id TEXT


-- migration 16 CanonicalizeModelSelections
-- add projection_projects default_model_selection_json TEXT

UPDATE projection_projects
SET default_model_selection_json = CASE
  WHEN default_model IS NULL THEN NULL
  ELSE json_object(
    'provider',
    CASE
      WHEN lower(default_model) LIKE '%claude%' THEN 'claudeAgent'
      ELSE 'codex'
    END,
    'model',
    default_model
  )
END
WHERE default_model_selection_json IS NULL;
-- add projection_threads model_selection_json TEXT

UPDATE projection_threads
SET model_selection_json = json_object(
  'provider',
  COALESCE(
    (
      SELECT provider_name
      FROM projection_thread_sessions
      WHERE projection_thread_sessions.thread_id = projection_threads.thread_id
    ),
    CASE
      WHEN lower(model) LIKE '%claude%' THEN 'claudeAgent'
      ELSE 'codex'
    END,
    'codex'
  ),
  'model',
  model
)
WHERE model_selection_json IS NULL;
ALTER TABLE projection_projects
DROP COLUMN default_model;
ALTER TABLE projection_threads
DROP COLUMN model;
UPDATE orchestration_events
SET payload_json = CASE
  WHEN json_type(payload_json, '$.defaultModel') = 'null' THEN json_remove(
    json_set(payload_json, '$.defaultModelSelection', json('null')),
    '$.defaultProvider',
    '$.defaultModel',
    '$.defaultModelOptions'
  )
  ELSE json_remove(
    json_set(
      payload_json,
      '$.defaultModelSelection',
      json_patch(
        json_object(
          'provider',
          CASE
            WHEN json_extract(payload_json, '$.defaultProvider') IS NOT NULL
            THEN json_extract(payload_json, '$.defaultProvider')
            WHEN lower(json_extract(payload_json, '$.defaultModel')) LIKE '%claude%'
            THEN 'claudeAgent'
            ELSE 'codex'
          END,
          'model',
          json_extract(payload_json, '$.defaultModel')
        ),
          CASE
            WHEN json_type(payload_json, '$.defaultModelOptions') IS NULL THEN '{}'
            WHEN json_type(payload_json, '$.defaultModelOptions.codex') IS NOT NULL
              OR json_type(payload_json, '$.defaultModelOptions.claudeAgent') IS NOT NULL
            THEN CASE
              WHEN (
              CASE
                WHEN json_extract(payload_json, '$.defaultProvider') IS NOT NULL
                THEN json_extract(payload_json, '$.defaultProvider')
                WHEN lower(json_extract(payload_json, '$.defaultModel')) LIKE '%claude%'
                THEN 'claudeAgent'
                ELSE 'codex'
                END
              ) = 'claudeAgent'
              THEN CASE
                WHEN json_type(payload_json, '$.defaultModelOptions.claudeAgent') IS NOT NULL
                THEN json_object(
                  'options',
                  json(json_extract(payload_json, '$.defaultModelOptions.claudeAgent'))
                )
                WHEN json_type(payload_json, '$.defaultModelOptions.codex') IS NOT NULL
                THEN json_object(
                  'options',
                  json(json_extract(payload_json, '$.defaultModelOptions.codex'))
                )
                ELSE '{}'
              END
              ELSE CASE
                WHEN json_type(payload_json, '$.defaultModelOptions.codex') IS NOT NULL
                THEN json_object(
                  'options',
                  json(json_extract(payload_json, '$.defaultModelOptions.codex'))
                )
                WHEN json_type(payload_json, '$.defaultModelOptions.claudeAgent') IS NOT NULL
                THEN json_object(
                  'options',
                  json(json_extract(payload_json, '$.defaultModelOptions.claudeAgent'))
                )
                ELSE '{}'
              END
            END
          ELSE json_object(
            'options',
            json(json_extract(payload_json, '$.defaultModelOptions'))
          )
        END
      )
    ),
    '$.defaultProvider',
    '$.defaultModel',
    '$.defaultModelOptions'
  )
END
WHERE event_type IN ('project.created', 'project.meta-updated')
  AND json_type(payload_json, '$.defaultModelSelection') IS NULL
  AND json_type(payload_json, '$.defaultModel') IS NOT NULL;
UPDATE orchestration_events
SET payload_json = json_remove(
  json_set(
    payload_json,
    '$.modelSelection',
    json_patch(
      json_object(
        'provider',
        CASE
          WHEN json_extract(payload_json, '$.provider') IS NOT NULL
          THEN json_extract(payload_json, '$.provider')
          WHEN lower(json_extract(payload_json, '$.model')) LIKE '%claude%'
          THEN 'claudeAgent'
          ELSE 'codex'
        END,
        'model',
        json_extract(payload_json, '$.model')
      ),
      CASE
        WHEN json_type(payload_json, '$.modelOptions') IS NULL THEN '{}'
        WHEN json_type(payload_json, '$.modelOptions.codex') IS NOT NULL
          OR json_type(payload_json, '$.modelOptions.claudeAgent') IS NOT NULL
        THEN CASE
          WHEN (
            CASE
              WHEN json_extract(payload_json, '$.provider') IS NOT NULL
              THEN json_extract(payload_json, '$.provider')
              WHEN lower(json_extract(payload_json, '$.model')) LIKE '%claude%'
              THEN 'claudeAgent'
              ELSE 'codex'
              END
          ) = 'claudeAgent'
          THEN CASE
            WHEN json_type(payload_json, '$.modelOptions.claudeAgent') IS NOT NULL
            THEN json_object(
              'options',
              json(json_extract(payload_json, '$.modelOptions.claudeAgent'))
            )
            WHEN json_type(payload_json, '$.modelOptions.codex') IS NOT NULL
            THEN json_object(
              'options',
              json(json_extract(payload_json, '$.modelOptions.codex'))
            )
            ELSE '{}'
          END
          ELSE CASE
            WHEN json_type(payload_json, '$.modelOptions.codex') IS NOT NULL
            THEN json_object(
              'options',
              json(json_extract(payload_json, '$.modelOptions.codex'))
            )
            WHEN json_type(payload_json, '$.modelOptions.claudeAgent') IS NOT NULL
            THEN json_object(
              'options',
              json(json_extract(payload_json, '$.modelOptions.claudeAgent'))
            )
            ELSE '{}'
          END
        END
        ELSE json_object('options', json(json_extract(payload_json, '$.modelOptions')))
      END
    )
  ),
  '$.provider',
  '$.model',
  '$.modelOptions'
)
WHERE event_type IN ('thread.created', 'thread.meta-updated', 'thread.turn-start-requested')
  AND json_type(payload_json, '$.modelSelection') IS NULL
  AND json_type(payload_json, '$.model') IS NOT NULL;
UPDATE orchestration_events
SET payload_json = json_set(
  payload_json,
  '$.modelSelection',
  json(json_object('provider', 'codex', 'model', 'gpt-5.5'))
)
WHERE event_type = 'thread.created'
  AND json_type(payload_json, '$.modelSelection') IS NULL
  AND json_type(payload_json, '$.model') IS NULL;

-- migration 17 ThreadHandoffMetadata
-- add projection_threads handoff_json TEXT

-- add projection_thread_messages source TEXT NOT NULL DEFAULT 'native'


-- migration 18 ProjectionThreadMessageMentions
-- add projection_thread_messages skills_json TEXT

-- add projection_thread_messages mentions_json TEXT


-- migration 19 ProjectionThreadsEnvMode
-- add projection_threads env_mode TEXT NOT NULL DEFAULT 'local'

UPDATE projection_threads
SET env_mode = CASE
  WHEN worktree_path IS NOT NULL THEN 'worktree'
  ELSE 'local'
END;

-- migration 20 ProjectionThreadsForkSource
-- add projection_threads fork_source_thread_id TEXT


-- migration 21 ProjectionThreadsAssociatedWorktree
-- add projection_threads associated_worktree_path TEXT

UPDATE projection_threads
SET associated_worktree_path = worktree_path
WHERE associated_worktree_path IS NULL;

-- migration 22 ProjectionThreadsAssociatedWorktreeBranch
-- add projection_threads associated_worktree_branch TEXT

UPDATE projection_threads
SET associated_worktree_branch = branch
WHERE associated_worktree_branch IS NULL;

-- migration 23 ProjectionThreadsAssociatedWorktreeRef
-- add projection_threads associated_worktree_ref TEXT

UPDATE projection_threads
SET associated_worktree_ref = COALESCE(associated_worktree_branch, branch)
WHERE associated_worktree_ref IS NULL
  AND COALESCE(associated_worktree_branch, branch) IS NOT NULL;

-- migration 24 ProjectionThreadsArchivedAt
-- add projection_threads archived_at TEXT


-- migration 25 ProjectionThreadsSubagents
-- add projection_threads parent_thread_id TEXT

-- add projection_threads subagent_agent_id TEXT

-- add projection_threads subagent_nickname TEXT

-- add projection_threads subagent_role TEXT

CREATE INDEX IF NOT EXISTS idx_projection_threads_parent_thread_id
ON projection_threads(parent_thread_id);

-- migration 26 ProjectionThreadShellSummary
-- add projection_threads latest_user_message_at TEXT

-- add projection_threads pending_approval_count INTEGER NOT NULL DEFAULT 0

-- add projection_threads pending_user_input_count INTEGER NOT NULL DEFAULT 0

-- add projection_threads has_actionable_proposed_plan INTEGER NOT NULL DEFAULT 0


-- migration 27 BackfillProjectionThreadShellSummary
INSERT OR IGNORE INTO projection_pending_approvals (
  request_id,
  thread_id,
  turn_id,
  status,
  decision,
  created_at,
  resolved_at
)
SELECT
  requested.request_id,
  requested.thread_id,
  requested.turn_id,
  'pending',
  NULL,
  requested.created_at,
  NULL
FROM (
  SELECT
    json_extract(payload_json, '$.requestId') AS request_id,
    thread_id,
    turn_id,
    created_at,
    ROW_NUMBER() OVER (
      PARTITION BY json_extract(payload_json, '$.requestId')
      ORDER BY created_at ASC, activity_id ASC
    ) AS row_number
  FROM projection_thread_activities
  WHERE kind = 'approval.requested'
    AND json_extract(payload_json, '$.requestId') IS NOT NULL
) AS requested
WHERE requested.row_number = 1;
WITH latest_resolutions AS (
  SELECT
    resolved.request_id,
    resolved.resolved_at,
    resolved.decision
  FROM (
    SELECT
      json_extract(payload_json, '$.requestId') AS request_id,
      created_at AS resolved_at,
      CASE
        WHEN json_extract(payload_json, '$.decision') IN (
          'accept',
          'acceptForSession',
          'decline',
          'cancel'
        )
        THEN json_extract(payload_json, '$.decision')
        ELSE NULL
      END AS decision,
      ROW_NUMBER() OVER (
        PARTITION BY json_extract(payload_json, '$.requestId')
        ORDER BY created_at DESC, activity_id DESC
      ) AS row_number
    FROM projection_thread_activities
    WHERE kind = 'approval.resolved'
      AND json_extract(payload_json, '$.requestId') IS NOT NULL
  ) AS resolved
  WHERE resolved.row_number = 1
)
UPDATE projection_pending_approvals
SET
  status = 'resolved',
  decision = (
    SELECT latest_resolutions.decision
    FROM latest_resolutions
    WHERE latest_resolutions.request_id = projection_pending_approvals.request_id
  ),
  resolved_at = (
    SELECT latest_resolutions.resolved_at
    FROM latest_resolutions
    WHERE latest_resolutions.request_id = projection_pending_approvals.request_id
  )
WHERE EXISTS (
  SELECT 1
  FROM latest_resolutions
  WHERE latest_resolutions.request_id = projection_pending_approvals.request_id
);
WITH latest_response_events AS (
  SELECT
    response.request_id,
    response.resolved_at,
    response.decision
  FROM (
    SELECT
      json_extract(payload_json, '$.requestId') AS request_id,
      occurred_at AS resolved_at,
      CASE
        WHEN json_extract(payload_json, '$.decision') IN (
          'accept',
          'acceptForSession',
          'decline',
          'cancel'
        )
        THEN json_extract(payload_json, '$.decision')
        ELSE NULL
      END AS decision,
      ROW_NUMBER() OVER (
        PARTITION BY json_extract(payload_json, '$.requestId')
        ORDER BY occurred_at DESC, sequence DESC
      ) AS row_number
    FROM orchestration_events
    WHERE event_type = 'thread.approval-response-requested'
      AND json_extract(payload_json, '$.requestId') IS NOT NULL
  ) AS response
  WHERE response.row_number = 1
)
UPDATE projection_pending_approvals
SET
  status = 'resolved',
  decision = (
    SELECT latest_response_events.decision
    FROM latest_response_events
    WHERE latest_response_events.request_id = projection_pending_approvals.request_id
  ),
  resolved_at = (
    SELECT latest_response_events.resolved_at
    FROM latest_response_events
    WHERE latest_response_events.request_id = projection_pending_approvals.request_id
  )
WHERE EXISTS (
  SELECT 1
  FROM latest_response_events
  WHERE latest_response_events.request_id = projection_pending_approvals.request_id
);
WITH latest_stale_failures AS (
  SELECT
    failure.request_id,
    failure.resolved_at
  FROM (
    SELECT
      json_extract(payload_json, '$.requestId') AS request_id,
      created_at AS resolved_at,
      ROW_NUMBER() OVER (
        PARTITION BY json_extract(payload_json, '$.requestId')
        ORDER BY created_at DESC, activity_id DESC
      ) AS row_number
    FROM projection_thread_activities
    WHERE kind = 'provider.approval.respond.failed'
      AND json_extract(payload_json, '$.requestId') IS NOT NULL
      AND (
        lower(COALESCE(json_extract(payload_json, '$.detail'), ''))
          LIKE '%stale pending approval request%'
        OR lower(COALESCE(json_extract(payload_json, '$.detail'), ''))
          LIKE '%unknown pending approval request%'
        OR lower(COALESCE(json_extract(payload_json, '$.detail'), ''))
          LIKE '%unknown pending permission request%'
      )
  ) AS failure
  WHERE failure.row_number = 1
)
UPDATE projection_pending_approvals
SET
  status = 'resolved',
  decision = NULL,
  resolved_at = (
    SELECT latest_stale_failures.resolved_at
    FROM latest_stale_failures
    WHERE latest_stale_failures.request_id = projection_pending_approvals.request_id
  )
WHERE status = 'pending'
  AND EXISTS (
    SELECT 1
    FROM latest_stale_failures
    WHERE latest_stale_failures.request_id = projection_pending_approvals.request_id
  );
UPDATE projection_threads
SET
  latest_user_message_at = (
    SELECT MAX(message.created_at)
    FROM projection_thread_messages AS message
    WHERE message.thread_id = projection_threads.thread_id
      AND message.role = 'user'
  ),
  pending_approval_count = COALESCE((
    SELECT COUNT(*)
    FROM projection_pending_approvals
    WHERE projection_pending_approvals.thread_id = projection_threads.thread_id
      AND projection_pending_approvals.status = 'pending'
  ), 0),
  pending_user_input_count = COALESCE((
    WITH latest_user_input_states AS (
      SELECT
        latest.request_id,
        latest.kind,
        latest.detail
      FROM (
        SELECT
          json_extract(activity.payload_json, '$.requestId') AS request_id,
          activity.kind,
          lower(COALESCE(json_extract(activity.payload_json, '$.detail'), '')) AS detail,
          ROW_NUMBER() OVER (
            PARTITION BY json_extract(activity.payload_json, '$.requestId')
            ORDER BY activity.created_at DESC, activity.activity_id DESC
          ) AS row_number
        FROM projection_thread_activities AS activity
        WHERE activity.thread_id = projection_threads.thread_id
          AND json_extract(activity.payload_json, '$.requestId') IS NOT NULL
          AND activity.kind IN (
            'user-input.requested',
            'user-input.resolved',
            'provider.user-input.respond.failed'
          )
      ) AS latest
      WHERE latest.row_number = 1
    )
    SELECT COUNT(*)
    FROM latest_user_input_states
    WHERE latest_user_input_states.kind = 'user-input.requested'
      OR (
        latest_user_input_states.kind = 'provider.user-input.respond.failed'
        AND latest_user_input_states.detail NOT LIKE '%stale pending user-input request%'
        AND latest_user_input_states.detail NOT LIKE '%unknown pending user-input request%'
      )
  ), 0),
  has_actionable_proposed_plan = COALESCE((
    SELECT CASE
      WHEN projection_threads.latest_turn_id IS NOT NULL
        AND EXISTS (
          SELECT 1
          FROM projection_thread_proposed_plans AS latest_turn_plan_exists
          WHERE latest_turn_plan_exists.thread_id = projection_threads.thread_id
            AND latest_turn_plan_exists.turn_id = projection_threads.latest_turn_id
        )
        THEN CASE
          WHEN (
            SELECT latest_turn_plan.implemented_at
            FROM projection_thread_proposed_plans AS latest_turn_plan
            WHERE latest_turn_plan.thread_id = projection_threads.thread_id
              AND latest_turn_plan.turn_id = projection_threads.latest_turn_id
            ORDER BY latest_turn_plan.updated_at DESC, latest_turn_plan.plan_id DESC
            LIMIT 1
          ) IS NULL
            THEN 1
            ELSE 0
          END
      WHEN EXISTS (
        SELECT 1
        FROM projection_thread_proposed_plans AS any_plan
        WHERE any_plan.thread_id = projection_threads.thread_id
      )
        THEN CASE
          WHEN (
            SELECT latest_plan.implemented_at
            FROM projection_thread_proposed_plans AS latest_plan
            WHERE latest_plan.thread_id = projection_threads.thread_id
            ORDER BY latest_plan.updated_at DESC, latest_plan.plan_id DESC
            LIMIT 1
          ) IS NULL
            THEN 1
            ELSE 0
          END
      ELSE 0
    END
  ), 0);

-- migration 28 ProjectionProjectsKind
-- add projection_projects kind TEXT NOT NULL DEFAULT 'project'


-- migration 29 ProjectionThreadsLastKnownPr
-- add projection_threads last_known_pr_json TEXT


-- migration 30 ProjectionThreadMessagesDispatchMode
-- add projection_thread_messages dispatch_mode TEXT


-- migration 31 ProjectionThreadsCreateBranchFlowCompleted
-- add projection_threads create_branch_flow_completed INTEGER NOT NULL DEFAULT 0


-- migration 32 ReconcileImportedSchemaLineage
CREATE INDEX IF NOT EXISTS idx_projection_threads_parent_thread_id
ON projection_threads(parent_thread_id);

-- migration 33 ProjectionThreadsSidechatSource
-- add projection_threads sidechat_source_thread_id TEXT


-- migration 34 AuthAccessManagement
CREATE TABLE IF NOT EXISTS auth_pairing_links (
  id TEXT PRIMARY KEY,
  credential TEXT NOT NULL UNIQUE,
  method TEXT NOT NULL,
  role TEXT NOT NULL,
  subject TEXT NOT NULL,
  label TEXT,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  consumed_at TEXT,
  revoked_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_auth_pairing_links_active
ON auth_pairing_links(revoked_at, consumed_at, expires_at);
CREATE TABLE IF NOT EXISTS auth_sessions (
  session_id TEXT PRIMARY KEY,
  subject TEXT NOT NULL,
  role TEXT NOT NULL,
  method TEXT NOT NULL,
  client_label TEXT,
  client_ip_address TEXT,
  client_user_agent TEXT,
  client_device_type TEXT NOT NULL DEFAULT 'unknown',
  client_os TEXT,
  client_browser TEXT,
  issued_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  last_connected_at TEXT,
  revoked_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_auth_sessions_active
ON auth_sessions(revoked_at, expires_at, issued_at);

-- migration 35 NormalizeLegacyModelSelectionOptions

-- migration 36 ProjectionThreadsPinned
-- add projection_threads is_pinned INTEGER NOT NULL DEFAULT 0


-- migration 37 ProjectionSnapshotCapIndexes
CREATE INDEX IF NOT EXISTS idx_projection_thread_messages_thread_created_desc
ON projection_thread_messages(thread_id, created_at DESC, message_id DESC);
CREATE INDEX IF NOT EXISTS idx_projection_thread_activities_thread_rank_desc
ON projection_thread_activities(
  thread_id,
  (CASE WHEN sequence IS NULL THEN 0 ELSE 1 END) DESC,
  sequence DESC,
  created_at DESC,
  activity_id DESC
);

-- migration 38 ReconcileLegacySidechatSource

-- migration 39 ReconcileLegacyPinnedThreads

-- migration 40 ProjectionThreadsPinnedMessagesNotes
-- add projection_threads pinned_messages_json TEXT

-- add projection_threads notes TEXT


-- migration 41 ProjectionProjectsPinned
-- add projection_projects is_pinned INTEGER NOT NULL DEFAULT 0


-- migration 42 ProjectionThreadsMarkers
-- add projection_threads thread_markers_json TEXT


-- migration 43 ProfileStatsIndexes
CREATE INDEX IF NOT EXISTS idx_projection_thread_messages_profile_prompt_activity
ON projection_thread_messages(role, source, created_at);
CREATE INDEX IF NOT EXISTS idx_orchestration_events_profile_turn_events
ON orchestration_events(event_type, stream_id);
CREATE INDEX IF NOT EXISTS idx_projection_thread_activities_profile_token_activity
ON projection_thread_activities(kind, thread_id, sequence, created_at, activity_id);

-- migration 44 Automations
CREATE TABLE IF NOT EXISTS automation_definitions (
  automation_id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  source_thread_id TEXT,
  name TEXT NOT NULL,
  prompt TEXT NOT NULL,
  schedule_json TEXT NOT NULL,
  enabled INTEGER NOT NULL,
  next_run_at TEXT,
  model_selection_json TEXT NOT NULL,
  provider_options_json TEXT,
  runtime_mode TEXT NOT NULL,
  interaction_mode TEXT NOT NULL,
  worktree_mode TEXT NOT NULL,
  mode TEXT NOT NULL,
  target_thread_id TEXT,
  max_iterations INTEGER,
  stop_on_error INTEGER NOT NULL,
  completion_policy_json TEXT NOT NULL DEFAULT '{"type":"none"}',
  completion_policy_version INTEGER NOT NULL DEFAULT 0,
  completion_policy_updated_at TEXT,
  minimum_interval_seconds INTEGER NOT NULL,
  max_runtime_seconds INTEGER,
  retry_policy_json TEXT NOT NULL,
  misfire_policy TEXT NOT NULL,
  acknowledged_risks_json TEXT NOT NULL,
  iteration_count INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  archived_at TEXT
);
CREATE TABLE IF NOT EXISTS automation_runs (
  run_id TEXT PRIMARY KEY,
  automation_id TEXT NOT NULL,
  project_id TEXT NOT NULL,
  thread_id TEXT,
  turn_id TEXT,
  trigger_type TEXT NOT NULL,
  status TEXT NOT NULL,
  scheduled_for TEXT NOT NULL,
  claimed_by TEXT,
  claimed_at TEXT,
  lease_expires_at TEXT,
  started_at TEXT,
  finished_at TEXT,
  thread_create_command_id TEXT,
  turn_start_command_id TEXT,
  message_id TEXT,
  error TEXT,
  result_json TEXT,
  permission_snapshot_json TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  FOREIGN KEY (automation_id) REFERENCES automation_definitions(automation_id)
);
CREATE TABLE IF NOT EXISTS automation_scheduler_leases (
  lease_key TEXT PRIMARY KEY,
  owner_id TEXT NOT NULL,
  acquired_at TEXT NOT NULL,
  heartbeat_at TEXT NOT NULL,
  lease_expires_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_automation_definitions_due
ON automation_definitions (enabled, archived_at, next_run_at, automation_id);
CREATE UNIQUE INDEX IF NOT EXISTS idx_automation_runs_unique_occurrence
ON automation_runs (automation_id, scheduled_for)
WHERE trigger_type = 'scheduled';
CREATE INDEX IF NOT EXISTS idx_automation_runs_recovery
ON automation_runs (status, lease_expires_at);
CREATE INDEX IF NOT EXISTS idx_automation_runs_history
ON automation_runs (automation_id, scheduled_for DESC, run_id DESC);
CREATE INDEX IF NOT EXISTS idx_automation_runs_project
ON automation_runs (project_id, scheduled_for DESC, run_id DESC);
CREATE INDEX IF NOT EXISTS idx_automation_runs_thread
ON automation_runs (thread_id, created_at DESC);

-- migration 45 AutomationPolicies
-- add automation_definitions minimum_interval_seconds INTEGER NOT NULL DEFAULT 60

-- add automation_definitions max_runtime_seconds INTEGER DEFAULT 3600

-- add automation_definitions retry_policy_json TEXT NOT NULL DEFAULT '{"type":"none"}'

-- add automation_definitions misfire_policy TEXT NOT NULL DEFAULT 'coalesce'

-- add automation_definitions acknowledged_risks_json TEXT NOT NULL DEFAULT '[]'


-- migration 46 AutomationCompletionPolicy
-- add automation_definitions completion_policy_json TEXT NOT NULL DEFAULT '{"type":"none"}'


-- migration 47 AutomationCompletionPolicyVersion
-- add automation_definitions completion_policy_version INTEGER NOT NULL DEFAULT 0

-- add automation_definitions completion_policy_updated_at TEXT

UPDATE automation_definitions
SET completion_policy_updated_at = COALESCE(
  completion_policy_updated_at,
  updated_at,
  created_at,
  '1970-01-01T00:00:00.000Z'
);

-- migration 48 AutomationCompletionEvaluationBacklog
CREATE INDEX IF NOT EXISTS idx_automation_runs_completion_eval
ON automation_runs (finished_at, run_id)
WHERE status = 'succeeded' AND finished_at IS NOT NULL;
CREATE VIEW IF NOT EXISTS automation_pending_completion_evaluations AS
SELECT
  runs.run_id,
  runs.automation_id,
  runs.thread_id,
  runs.finished_at
FROM automation_runs runs
INNER JOIN automation_definitions definitions
  ON definitions.automation_id = runs.automation_id
WHERE runs.status = 'succeeded'
  AND definitions.enabled = 1
  AND definitions.archived_at IS NULL
  AND definitions.mode = 'heartbeat'
  AND json_extract(definitions.completion_policy_json, '$.type') = 'ai-evaluated'
  AND runs.finished_at IS NOT NULL
  AND (
    json_extract(runs.permission_snapshot_json, '$.completionPolicyVersion') =
      definitions.completion_policy_version
    OR (
      json_type(runs.permission_snapshot_json, '$.completionPolicyVersion') IS NULL
      AND COALESCE(runs.started_at, runs.created_at) >
        COALESCE(
          definitions.completion_policy_updated_at,
          definitions.updated_at,
          definitions.created_at,
          '1970-01-01T00:00:00.000Z'
        )
    )
  )
  AND (
    runs.result_json IS NULL
    OR json_type(runs.result_json, '$.completionEvaluation') IS NULL
  );

-- migration 49 ProjectionThreadMessagesDispatchOrigin
-- add projection_thread_messages dispatch_origin TEXT


-- migration 50 ProfileStatsArchive
CREATE TABLE IF NOT EXISTS profile_stats_deleted_threads (
  thread_id TEXT PRIMARY KEY,
  project_id TEXT,
  deleted_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS profile_stats_deleted_prompts (
  thread_id TEXT NOT NULL,
  project_id TEXT,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_profile_stats_deleted_prompts_thread
ON profile_stats_deleted_prompts(thread_id);
CREATE TABLE IF NOT EXISTS profile_stats_deleted_turns (
  thread_id TEXT NOT NULL,
  provider TEXT,
  model TEXT,
  reasoning TEXT,
  turn_count INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_profile_stats_deleted_turns_thread
ON profile_stats_deleted_turns(thread_id);
CREATE TABLE IF NOT EXISTS profile_stats_deleted_skills (
  thread_id TEXT NOT NULL,
  name TEXT NOT NULL,
  kind TEXT NOT NULL,
  run_count INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_profile_stats_deleted_skills_thread
ON profile_stats_deleted_skills(thread_id);
CREATE TABLE IF NOT EXISTS profile_stats_deleted_tokens (
  thread_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  provider TEXT,
  tokens INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_profile_stats_deleted_tokens_thread
ON profile_stats_deleted_tokens(thread_id);

-- migration 51 ProfileStatsDeletedTokensModel
-- add profile_stats_deleted_tokens model TEXT


-- migration 52 ProjectionThreadUserMessageSummaryIndex
CREATE INDEX IF NOT EXISTS idx_projection_thread_messages_thread_role_created_desc
ON projection_thread_messages(thread_id, role, created_at DESC, message_id DESC);

-- migration 53 BackfillThreadActivitySequence
DROP TABLE IF EXISTS temp_saint_activity_sequences;
CREATE TEMP TABLE temp_saint_activity_sequences (
  activity_id TEXT PRIMARY KEY,
  sequence INTEGER NOT NULL
) WITHOUT ROWID;
INSERT INTO temp_saint_activity_sequences (activity_id, sequence)
SELECT
  json_extract(payload_json, '$.activity.id') AS activity_id,
  MAX(sequence) AS sequence
FROM orchestration_events
WHERE event_type = 'thread.activity-appended'
  AND json_type(payload_json, '$.activity.id') = 'text'
GROUP BY activity_id;
UPDATE projection_thread_activities
SET sequence = (
  SELECT temp_saint_activity_sequences.sequence
  FROM temp_saint_activity_sequences
  WHERE temp_saint_activity_sequences.activity_id = projection_thread_activities.activity_id
)
WHERE sequence IS NULL
  AND EXISTS (
    SELECT 1
    FROM temp_saint_activity_sequences
    WHERE temp_saint_activity_sequences.activity_id = projection_thread_activities.activity_id
  );
DROP TABLE temp_saint_activity_sequences;

-- migration 54 DurableProviderCommandDelivery

-- migration 55 ManagedAttachments
CREATE TABLE IF NOT EXISTS managed_attachment_blobs (
  attachment_id TEXT PRIMARY KEY,
  owner_thread_id TEXT NOT NULL CHECK (length(owner_thread_id) > 0),
  owner_kind TEXT NOT NULL CHECK (length(owner_kind) > 0),
  owner_id TEXT NOT NULL CHECK (length(owner_id) > 0),
  kind TEXT NOT NULL CHECK (kind IN ('image', 'file')),
  original_name TEXT NOT NULL CHECK (length(original_name) BETWEEN 1 AND 255),
  mime_type TEXT NOT NULL CHECK (length(mime_type) BETWEEN 1 AND 100),
  reserved_bytes INTEGER NOT NULL CHECK (reserved_bytes >= 0),
  size_bytes INTEGER CHECK (
    size_bytes IS NULL OR (size_bytes >= 0 AND size_bytes <= reserved_bytes)
  ),
  sha256 TEXT CHECK (
    sha256 IS NULL OR (
      length(sha256) = 64 AND
      sha256 NOT GLOB '*[^0-9a-f]*'
    )
  ),
  relative_path TEXT NOT NULL UNIQUE CHECK (
    length(relative_path) > 0 AND
    relative_path NOT LIKE '/%' AND
    relative_path NOT LIKE '../%' AND
    relative_path NOT LIKE '%/../%' AND
    instr(relative_path, char(0)) = 0
  ),
  state TEXT NOT NULL CHECK (
    state IN ('uploading', 'staged', 'claimed', 'deleting', 'deleted')
  ),
  staging_expires_at TEXT,
  claim_command_id TEXT,
  claim_message_id TEXT,
  claimed_at TEXT,
  delete_reason TEXT,
  delete_requested_at TEXT,
  deleted_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  CHECK (
    (state = 'uploading' AND size_bytes IS NULL AND sha256 IS NULL AND
      claim_command_id IS NULL AND claim_message_id IS NULL AND claimed_at IS NULL AND
      delete_reason IS NULL AND delete_requested_at IS NULL AND deleted_at IS NULL) OR
    (state = 'staged' AND size_bytes IS NOT NULL AND sha256 IS NOT NULL AND
      staging_expires_at IS NOT NULL AND claim_command_id IS NULL AND
      claim_message_id IS NULL AND claimed_at IS NULL AND
      delete_reason IS NULL AND delete_requested_at IS NULL AND deleted_at IS NULL) OR
    (state = 'claimed' AND size_bytes IS NOT NULL AND sha256 IS NOT NULL AND
      claim_command_id IS NOT NULL AND claim_message_id IS NOT NULL AND
      claimed_at IS NOT NULL AND delete_reason IS NULL AND
      delete_requested_at IS NULL AND deleted_at IS NULL) OR
    (state = 'deleting' AND delete_reason IS NOT NULL AND
      delete_requested_at IS NOT NULL AND deleted_at IS NULL) OR
    (state = 'deleted' AND delete_reason IS NOT NULL AND
      delete_requested_at IS NOT NULL AND deleted_at IS NOT NULL)
  )
);
CREATE TABLE IF NOT EXISTS managed_attachment_cleanup_jobs (
  attachment_id TEXT PRIMARY KEY,
  reason TEXT NOT NULL CHECK (length(reason) > 0),
  attempt_count INTEGER NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
  next_attempt_at TEXT NOT NULL,
  lease_owner TEXT,
  lease_expires_at TEXT,
  last_error TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  FOREIGN KEY (attachment_id)
    REFERENCES managed_attachment_blobs(attachment_id)
    ON DELETE CASCADE,
  CHECK (
    (lease_owner IS NULL AND lease_expires_at IS NULL) OR
    (lease_owner IS NOT NULL AND length(lease_owner) > 0 AND lease_expires_at IS NOT NULL)
  )
);
CREATE INDEX IF NOT EXISTS idx_managed_attachment_blobs_state_expiry
ON managed_attachment_blobs(state, staging_expires_at, attachment_id);
CREATE INDEX IF NOT EXISTS idx_managed_attachment_blobs_state_reserved
ON managed_attachment_blobs(state, reserved_bytes);
CREATE INDEX IF NOT EXISTS idx_managed_attachment_blobs_owner_thread
ON managed_attachment_blobs(owner_thread_id, state, attachment_id);
CREATE INDEX IF NOT EXISTS idx_managed_attachment_blobs_owner_principal
ON managed_attachment_blobs(owner_kind, owner_id, state, attachment_id);
CREATE INDEX IF NOT EXISTS idx_managed_attachment_blobs_claim
ON managed_attachment_blobs(claim_command_id, claim_message_id, attachment_id);
CREATE INDEX IF NOT EXISTS idx_managed_attachment_cleanup_jobs_due
ON managed_attachment_cleanup_jobs(next_attempt_at, lease_expires_at, attachment_id);
CREATE TRIGGER IF NOT EXISTS trg_managed_attachment_blobs_immutable_metadata
BEFORE UPDATE OF
  owner_thread_id,
  owner_kind,
  owner_id,
  kind,
  original_name,
  mime_type,
  reserved_bytes,
  relative_path
ON managed_attachment_blobs
BEGIN
  SELECT RAISE(ABORT, 'managed attachment metadata is immutable');
END;
CREATE TRIGGER IF NOT EXISTS trg_managed_attachment_blobs_immutable_content
BEFORE UPDATE OF size_bytes, sha256
ON managed_attachment_blobs
WHEN
  (OLD.size_bytes IS NOT NULL AND NEW.size_bytes IS NOT OLD.size_bytes) OR
  (OLD.sha256 IS NOT NULL AND NEW.sha256 IS NOT OLD.sha256) OR
  ((OLD.size_bytes IS NULL OR OLD.sha256 IS NULL) AND NEW.state <> 'staged')
BEGIN
  SELECT RAISE(ABORT, 'managed attachment content identity is immutable');
END;
CREATE TRIGGER IF NOT EXISTS trg_managed_attachment_blobs_state_transition
BEFORE UPDATE OF state
ON managed_attachment_blobs
WHEN NOT (
  NEW.state = OLD.state OR
  (OLD.state = 'uploading' AND NEW.state IN ('staged', 'deleting')) OR
  (OLD.state = 'staged' AND NEW.state IN ('claimed', 'deleting')) OR
  (OLD.state = 'claimed' AND NEW.state = 'deleting') OR
  (OLD.state = 'deleting' AND NEW.state = 'deleted')
)
BEGIN
  SELECT RAISE(ABORT, 'invalid managed attachment state transition');
END;

-- migration 56 CommandReceiptFingerprints
-- add orchestration_command_receipts fingerprint_version INTEGER CHECK (fingerprint_version IS NULL OR fingerprint_version > 0)

-- add orchestration_command_receipts command_fingerprint TEXT CHECK ( command_fingerprint IS NULL OR ( length(command_fingerprint) = 64 AND command_fingerprint NOT GLOB '*[^0-9a-f]*' ) )

CREATE TRIGGER IF NOT EXISTS orchestration_command_receipts_fingerprint_insert_guard
BEFORE INSERT ON orchestration_command_receipts
WHEN (NEW.fingerprint_version IS NULL) <> (NEW.command_fingerprint IS NULL)
BEGIN
  SELECT RAISE(ABORT, 'command receipt fingerprint fields must both be null or both be set');
END;
CREATE TRIGGER IF NOT EXISTS orchestration_command_receipts_fingerprint_update_guard
BEFORE UPDATE OF fingerprint_version, command_fingerprint
ON orchestration_command_receipts
WHEN (NEW.fingerprint_version IS NULL) <> (NEW.command_fingerprint IS NULL)
BEGIN
  SELECT RAISE(ABORT, 'command receipt fingerprint fields must both be null or both be set');
END;

-- migration 57 ThreadScopedProjectionMessageIdentity
DROP TABLE IF EXISTS projection_thread_messages_v57;
CREATE TABLE IF NOT EXISTS projection_thread_messages_v57 (
  message_id TEXT NOT NULL,
  thread_id TEXT NOT NULL,
  turn_id TEXT,
  role TEXT NOT NULL,
  text TEXT NOT NULL,
  is_streaming INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  attachments_json TEXT,
  source TEXT NOT NULL DEFAULT 'native',
  skills_json TEXT,
  mentions_json TEXT,
  dispatch_mode TEXT,
  dispatch_origin TEXT,
  PRIMARY KEY (thread_id, message_id)
);
INSERT INTO projection_thread_messages_v57 (
  message_id,
  thread_id,
  turn_id,
  role,
  text,
  is_streaming,
  created_at,
  updated_at,
  attachments_json,
  source,
  skills_json,
  mentions_json,
  dispatch_mode,
  dispatch_origin
)
SELECT
  message_id,
  thread_id,
  turn_id,
  role,
  text,
  is_streaming,
  created_at,
  updated_at,
  attachments_json,
  source,
  skills_json,
  mentions_json,
  dispatch_mode,
  dispatch_origin
FROM projection_thread_messages;
DROP TABLE projection_thread_messages;
ALTER TABLE projection_thread_messages_v57
RENAME TO projection_thread_messages;
CREATE INDEX IF NOT EXISTS idx_projection_thread_messages_message_id
ON projection_thread_messages(message_id);
CREATE INDEX IF NOT EXISTS idx_projection_thread_messages_thread_created
ON projection_thread_messages(thread_id, created_at);
CREATE INDEX IF NOT EXISTS idx_projection_thread_messages_thread_created_desc
ON projection_thread_messages(thread_id, created_at DESC, message_id DESC);
CREATE INDEX IF NOT EXISTS idx_projection_thread_messages_profile_prompt_activity
ON projection_thread_messages(role, source, created_at);
CREATE INDEX IF NOT EXISTS idx_projection_thread_messages_thread_role_created_desc
ON projection_thread_messages(thread_id, role, created_at DESC, message_id DESC);

-- migration 58 ThreadScopedPendingApprovalIdentity
DROP TABLE IF EXISTS projection_pending_approvals_v58;
CREATE TABLE IF NOT EXISTS projection_pending_approvals_v58 (
  request_id TEXT NOT NULL,
  thread_id TEXT NOT NULL,
  turn_id TEXT,
  status TEXT NOT NULL,
  decision TEXT,
  created_at TEXT NOT NULL,
  resolved_at TEXT,
  PRIMARY KEY (thread_id, request_id)
);
INSERT INTO projection_pending_approvals_v58 (
  request_id,
  thread_id,
  turn_id,
  status,
  decision,
  created_at,
  resolved_at
)
SELECT
  request_id,
  thread_id,
  turn_id,
  status,
  decision,
  created_at,
  resolved_at
FROM projection_pending_approvals;
DROP TABLE projection_pending_approvals;
ALTER TABLE projection_pending_approvals_v58
RENAME TO projection_pending_approvals;
CREATE INDEX IF NOT EXISTS idx_projection_pending_approvals_thread_status
ON projection_pending_approvals(thread_id, status);
CREATE INDEX IF NOT EXISTS idx_projection_pending_approvals_request_id
ON projection_pending_approvals(request_id);

-- migration 59 ProviderSessionLifecycleGeneration
-- add provider_session_runtime lifecycle_generation TEXT NOT NULL DEFAULT 'legacy'


-- migration 60 PendingApprovalLifecycleGeneration
-- add projection_pending_approvals lifecycle_generation TEXT


-- migration 61 PendingApprovalSettlementState
-- add projection_pending_approvals response_command_id TEXT

-- add projection_pending_approvals response_requested_at TEXT

UPDATE projection_pending_approvals
SET status = 'confirmed'
WHERE status = 'resolved';

-- migration 62 PendingInteractionSettlementParity
DROP TABLE IF EXISTS projection_pending_interactions_v62;
CREATE TABLE IF NOT EXISTS projection_pending_interactions_v62 (
  interaction_kind TEXT NOT NULL,
  request_id TEXT NOT NULL,
  thread_id TEXT NOT NULL,
  turn_id TEXT,
  lifecycle_generation TEXT,
  status TEXT NOT NULL,
  decision TEXT,
  response_command_id TEXT,
  response_requested_at TEXT,
  created_at TEXT NOT NULL,
  resolved_at TEXT,
  PRIMARY KEY (thread_id, interaction_kind, request_id)
);
INSERT INTO projection_pending_interactions_v62 (
  interaction_kind,
  request_id,
  thread_id,
  turn_id,
  lifecycle_generation,
  status,
  decision,
  response_command_id,
  response_requested_at,
  created_at,
  resolved_at
)
SELECT
  'approval',
  request_id,
  thread_id,
  turn_id,
  lifecycle_generation,
  status,
  decision,
  response_command_id,
  response_requested_at,
  created_at,
  resolved_at
FROM projection_pending_approvals;
DROP TABLE projection_pending_approvals;
ALTER TABLE projection_pending_interactions_v62
RENAME TO projection_pending_interactions;
CREATE INDEX IF NOT EXISTS idx_projection_pending_interactions_thread_kind_status
ON projection_pending_interactions(thread_id, interaction_kind, status);
CREATE INDEX IF NOT EXISTS idx_projection_pending_interactions_request_id
ON projection_pending_interactions(request_id);
DELETE FROM projection_state
WHERE projector = 'projection.pending-approvals';

-- migration 63 ProjectionMessageCausalSequence
-- add projection_thread_messages sequence INTEGER

UPDATE projection_thread_messages
SET sequence = (
  SELECT MIN(events.sequence)
  FROM orchestration_events AS events
  WHERE events.aggregate_kind = 'thread'
    AND events.stream_id = projection_thread_messages.thread_id
    AND events.event_type = 'thread.message-sent'
    AND json_extract(events.payload_json, '$.messageId') = projection_thread_messages.message_id
)
WHERE sequence IS NULL;
CREATE INDEX IF NOT EXISTS idx_projection_thread_messages_thread_sequence
ON projection_thread_messages(thread_id, sequence, message_id);

-- migration 64 DurableProviderCommandDeliveryCutover
CREATE TABLE IF NOT EXISTS orchestration_consumer_state (
  consumer_name TEXT PRIMARY KEY,
  last_acked_sequence INTEGER NOT NULL CHECK (last_acked_sequence >= 0),
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS orchestration_event_deliveries (
  consumer_name TEXT NOT NULL,
  event_sequence INTEGER NOT NULL,
  thread_id TEXT NOT NULL,
  state TEXT NOT NULL CHECK (
    state IN ('inflight', 'retry', 'succeeded', 'dead', 'uncertain')
  ),
  claim_owner TEXT,
  claimed_at TEXT,
  claim_expires_at TEXT,
  attempt_count INTEGER NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
  last_error TEXT,
  completed_at TEXT,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (consumer_name, event_sequence),
  FOREIGN KEY (consumer_name)
    REFERENCES orchestration_consumer_state(consumer_name)
    ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_orchestration_event_deliveries_state_sequence
ON orchestration_event_deliveries(consumer_name, state, event_sequence);
CREATE INDEX IF NOT EXISTS idx_orchestration_event_deliveries_thread_state
ON orchestration_event_deliveries(consumer_name, thread_id, state, event_sequence);
INSERT INTO orchestration_consumer_state (
  consumer_name,
  last_acked_sequence,
  created_at,
  updated_at
)
SELECT
  'provider-command-reactor.v1',
  COALESCE(MAX(sequence), 0),
  strftime('%Y-%m-%dT%H:%M:%fZ','now'),
  strftime('%Y-%m-%dT%H:%M:%fZ','now')
FROM orchestration_events
WHERE 1 = 1
ON CONFLICT (consumer_name) DO NOTHING;

-- migration 65 DurableQueuedTurnPromotions
CREATE TABLE IF NOT EXISTS queued_turn_promotions (
  queued_event_sequence INTEGER PRIMARY KEY,
  thread_id TEXT NOT NULL,
  message_id TEXT NOT NULL,
  dispatch_mode TEXT NOT NULL CHECK (dispatch_mode IN ('queue', 'steer')),
  state TEXT NOT NULL CHECK (state IN ('queued', 'promoting', 'promoted', 'cancelled')),
  claim_owner TEXT,
  claimed_at TEXT,
  claim_expires_at TEXT,
  attempt_count INTEGER NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  promoted_at TEXT,
  FOREIGN KEY (queued_event_sequence) REFERENCES orchestration_events(sequence) ON DELETE RESTRICT
);
CREATE INDEX IF NOT EXISTS idx_queued_turn_promotions_thread_state_order
ON queued_turn_promotions(thread_id, state, dispatch_mode, queued_event_sequence);
CREATE INDEX IF NOT EXISTS idx_queued_turn_promotions_state_expiry
ON queued_turn_promotions(state, claim_expires_at);
CREATE UNIQUE INDEX IF NOT EXISTS idx_queued_turn_promotions_active_message
ON queued_turn_promotions(thread_id, message_id)
WHERE state IN ('queued', 'promoting');

-- migration 66 DurableProviderRuntimeEvents
CREATE TABLE IF NOT EXISTS provider_runtime_events (
  sequence INTEGER PRIMARY KEY AUTOINCREMENT,
  event_id TEXT NOT NULL UNIQUE,
  thread_id TEXT NOT NULL,
  turn_id TEXT,
  lifecycle_generation TEXT,
  event_type TEXT NOT NULL,
  event_json TEXT NOT NULL
    CHECK (length(CAST(event_json AS BLOB)) <= 2097152),
  persisted_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_provider_runtime_events_thread_sequence
ON provider_runtime_events(thread_id, sequence);
CREATE INDEX IF NOT EXISTS idx_provider_runtime_events_turn_sequence
ON provider_runtime_events(thread_id, turn_id, sequence);
CREATE TABLE IF NOT EXISTS provider_runtime_open_turns (
  thread_id TEXT NOT NULL,
  turn_id TEXT NOT NULL,
  first_sequence INTEGER NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (thread_id, turn_id)
);
CREATE TABLE IF NOT EXISTS provider_runtime_event_consumers (
  consumer_name TEXT PRIMARY KEY,
  last_acked_sequence INTEGER NOT NULL DEFAULT 0
    CHECK (last_acked_sequence >= 0),
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
INSERT INTO provider_runtime_event_consumers (
  consumer_name, last_acked_sequence, created_at, updated_at
) VALUES (
  'provider-runtime-ingestion.v1', 0, strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now')
)
ON CONFLICT (consumer_name) DO NOTHING;

-- migration 67 ProviderDeliveryReconciliation
CREATE TABLE IF NOT EXISTS provider_delivery_reconciliations (
  reconciliation_id TEXT PRIMARY KEY,
  consumer_name TEXT NOT NULL,
  event_sequence INTEGER NOT NULL,
  thread_id TEXT NOT NULL,
  previous_state TEXT NOT NULL CHECK (previous_state IN ('dead', 'uncertain')),
  outcome TEXT NOT NULL CHECK (outcome IN ('accepted', 'safe_retry', 'abandon')),
  reconciled_by TEXT NOT NULL,
  note TEXT,
  reconciled_at TEXT NOT NULL,
  FOREIGN KEY (consumer_name, event_sequence)
    REFERENCES orchestration_event_deliveries(consumer_name, event_sequence)
    ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_provider_delivery_reconciliations_delivery
ON provider_delivery_reconciliations(consumer_name, event_sequence, reconciled_at DESC);

-- migration 68 GitHandoffOperations
CREATE TABLE IF NOT EXISTS git_handoff_operations (
  command_id TEXT PRIMARY KEY,
  thread_id TEXT NOT NULL,
  input_json TEXT NOT NULL,
  phase TEXT NOT NULL CHECK (phase IN ('pending', 'git_applied', 'completed', 'uncertain')),
  result_json TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_git_handoff_operations_recovery
ON git_handoff_operations(phase, updated_at, command_id);

-- migration 69 ProjectPullRequestPins
CREATE TABLE IF NOT EXISTS project_pull_request_pins (
  project_id TEXT NOT NULL,
  repository_key TEXT NOT NULL,
  pull_request_number INTEGER NOT NULL CHECK (pull_request_number > 0),
  PRIMARY KEY (project_id, repository_key, pull_request_number)
);
CREATE TRIGGER IF NOT EXISTS trg_project_pull_request_pins_limit
BEFORE INSERT ON project_pull_request_pins
WHEN
  NOT EXISTS (
    SELECT 1
    FROM project_pull_request_pins
    WHERE project_id = NEW.project_id
      AND repository_key = NEW.repository_key
      AND pull_request_number = NEW.pull_request_number
  )
  AND (
    SELECT COUNT(*)
    FROM project_pull_request_pins
    WHERE project_id = NEW.project_id
  ) >= 20
BEGIN
  SELECT RAISE(ABORT, 'project pull request pin limit exceeded');
END;

-- migration 70 AgentGatewayOperations
CREATE TABLE IF NOT EXISTS agent_gateway_operations (
  operation_id TEXT PRIMARY KEY,
  caller_thread_id TEXT NOT NULL,
  caller_turn_id TEXT NOT NULL,
  operation_kind TEXT NOT NULL CHECK (operation_kind IN ('create_threads')),
  request_id TEXT NOT NULL CHECK (length(request_id) BETWEEN 1 AND 256),
  fingerprint TEXT NOT NULL,
  requested_count INTEGER NOT NULL CHECK (requested_count BETWEEN 1 AND 20),
  plan_json TEXT NOT NULL,
  status TEXT NOT NULL CHECK (
    status IN ('reserved', 'dispatching', 'completed', 'failed', 'compensating')
  ),
  result_json TEXT,
  error_json TEXT,
  caller_purged_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (caller_thread_id, caller_turn_id, operation_kind)
);
CREATE INDEX IF NOT EXISTS idx_agent_gateway_operations_status
ON agent_gateway_operations (status, updated_at);

-- migration 71 ProjectionThreadsGatewayProvenance
-- add projection_threads creation_source TEXT

-- add projection_threads source_thread_id TEXT

-- add projection_threads source_turn_id TEXT

-- add projection_threads gateway_operation_id TEXT

-- add projection_threads gateway_operation_index INTEGER

CREATE INDEX IF NOT EXISTS idx_projection_threads_gateway_operation
ON projection_threads (gateway_operation_id, gateway_operation_index);

-- migration 72 AgentGatewayOperationRetention
-- add agent_gateway_operations caller_purged_at TEXT


-- migration 73 OperationalDiagnostics
CREATE TABLE IF NOT EXISTS operational_diagnostics (
  sequence INTEGER PRIMARY KEY AUTOINCREMENT,
  thread_id TEXT,
  source TEXT NOT NULL CHECK (source IN ('server', 'browser')),
  diagnostic_kind TEXT NOT NULL,
  severity TEXT NOT NULL CHECK (severity IN ('info', 'warning', 'error')),
  code TEXT,
  detail_json TEXT NOT NULL,
  occurred_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_operational_diagnostics_thread_sequence
ON operational_diagnostics(thread_id, sequence DESC);
CREATE INDEX IF NOT EXISTS idx_operational_diagnostics_occurred_at
ON operational_diagnostics(occurred_at);

-- migration 74 ExternalMcpIntegrations
CREATE TABLE IF NOT EXISTS external_mcp_integrations (
  integration_id TEXT PRIMARY KEY,
  name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 120),
  audience TEXT NOT NULL CHECK (audience = 'saint.external-mcp'),
  client_kind TEXT NOT NULL CHECK (
    client_kind IN ('codex', 'claudeCode', 'claudeDesktop', 'other')
  ),
  credential_hash TEXT UNIQUE,
  capabilities_json TEXT NOT NULL,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  last_used_at TEXT,
  paired_at TEXT,
  revoked_at TEXT,
  rate_limit_per_minute INTEGER NOT NULL CHECK (rate_limit_per_minute BETWEEN 1 AND 10000),
  concurrency_limit INTEGER NOT NULL CHECK (concurrency_limit BETWEEN 1 AND 100)
);
CREATE TABLE IF NOT EXISTS external_mcp_integration_projects (
  integration_id TEXT NOT NULL REFERENCES external_mcp_integrations(integration_id)
    ON DELETE CASCADE,
  project_id TEXT NOT NULL,
  PRIMARY KEY (integration_id, project_id)
);
CREATE TABLE IF NOT EXISTS external_mcp_pairing_codes (
  pairing_hash TEXT PRIMARY KEY,
  integration_id TEXT NOT NULL UNIQUE REFERENCES external_mcp_integrations(integration_id)
    ON DELETE CASCADE,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  consumed_at TEXT
);
CREATE TABLE IF NOT EXISTS external_mcp_operations (
  operation_id TEXT PRIMARY KEY,
  integration_id TEXT NOT NULL REFERENCES external_mcp_integrations(integration_id),
  request_id TEXT NOT NULL CHECK (length(request_id) BETWEEN 1 AND 256),
  fingerprint TEXT NOT NULL,
  requested_count INTEGER NOT NULL CHECK (requested_count = 1),
  plan_json TEXT NOT NULL,
  status TEXT NOT NULL CHECK (
    status IN ('reserved', 'dispatching', 'completed', 'failed', 'compensating')
  ),
  result_json TEXT,
  error_json TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (integration_id, request_id)
);
CREATE INDEX IF NOT EXISTS idx_external_mcp_operations_status
ON external_mcp_operations (status, updated_at);
CREATE TABLE IF NOT EXISTS external_mcp_tasks (
  integration_id TEXT NOT NULL REFERENCES external_mcp_integrations(integration_id),
  operation_id TEXT NOT NULL UNIQUE REFERENCES external_mcp_operations(operation_id),
  request_id TEXT NOT NULL,
  thread_id TEXT NOT NULL UNIQUE,
  project_id TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('planned', 'created', 'failed')),
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (integration_id, thread_id)
);
CREATE INDEX IF NOT EXISTS idx_external_mcp_tasks_project
ON external_mcp_tasks (integration_id, project_id, status, updated_at);
CREATE TABLE IF NOT EXISTS external_mcp_audit_log (
  audit_id TEXT PRIMARY KEY,
  integration_id TEXT NOT NULL REFERENCES external_mcp_integrations(integration_id),
  tool TEXT NOT NULL,
  request_id TEXT,
  project_id TEXT,
  runtime_mode TEXT,
  environment TEXT,
  outcome TEXT NOT NULL,
  created_task_ids_json TEXT NOT NULL DEFAULT '[]',
  detail TEXT,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_external_mcp_audit_rate
ON external_mcp_audit_log (integration_id, created_at);
CREATE TABLE IF NOT EXISTS external_mcp_rate_windows (
  integration_id TEXT PRIMARY KEY REFERENCES external_mcp_integrations(integration_id)
    ON DELETE CASCADE,
  window_id INTEGER NOT NULL,
  admitted_count INTEGER NOT NULL DEFAULT 0,
  rejected_count INTEGER NOT NULL DEFAULT 0,
  rejection_audit_id TEXT,
  updated_at TEXT NOT NULL
);

-- migration 75 ExternalMcpActiveCapacity
DROP VIEW IF EXISTS external_mcp_active_capacity_claims;
CREATE VIEW external_mcp_active_capacity_claims AS
SELECT operations.integration_id, operations.operation_id
FROM external_mcp_operations AS operations
WHERE operations.status IN ('reserved', 'dispatching', 'compensating')

UNION

SELECT tasks.integration_id, tasks.operation_id
FROM external_mcp_tasks AS tasks
INNER JOIN external_mcp_operations AS operations
  ON operations.operation_id = tasks.operation_id
WHERE tasks.status IN ('planned', 'created', 'failed')
  AND COALESCE((
    SELECT CASE
      WHEN sessions.status = 'error' THEN 'error'
      WHEN sessions.status IN ('interrupted', 'stopped') THEN 'interrupted'
      ELSE COALESCE(
        turns.state,
        CASE
          WHEN tasks.status = 'failed' AND operations.status <> 'compensating'
            THEN 'completed'
          ELSE 'pending'
        END
      )
    END
    FROM projection_threads AS threads
    LEFT JOIN projection_thread_sessions AS sessions
      ON sessions.thread_id = threads.thread_id
    LEFT JOIN projection_turns AS turns
      ON turns.thread_id = threads.thread_id
     AND turns.turn_id = threads.latest_turn_id
    WHERE threads.thread_id = tasks.thread_id
    LIMIT 1
  ), CASE
    WHEN tasks.status = 'failed' AND operations.status <> 'compensating' THEN 'completed'
    ELSE 'pending'
  END) IN ('pending', 'running');

-- migration 76 ExternalMcpHardening
-- add external_mcp_integrations client_kind TEXT NOT NULL DEFAULT 'other' CHECK (client_kind IN ('codex', 'claudeCode', 'claudeDesktop', 'other'))

CREATE TABLE IF NOT EXISTS external_mcp_rate_windows (
  integration_id TEXT PRIMARY KEY REFERENCES external_mcp_integrations(integration_id)
    ON DELETE CASCADE,
  window_id INTEGER NOT NULL,
  admitted_count INTEGER NOT NULL DEFAULT 0,
  rejected_count INTEGER NOT NULL DEFAULT 0,
  rejection_audit_id TEXT,
  updated_at TEXT NOT NULL
);
DROP VIEW IF EXISTS external_mcp_active_capacity_claims;
CREATE VIEW external_mcp_active_capacity_claims AS
SELECT operations.integration_id, operations.operation_id
FROM external_mcp_operations AS operations
WHERE operations.status IN ('reserved', 'dispatching', 'compensating')

UNION

SELECT tasks.integration_id, tasks.operation_id
FROM external_mcp_tasks AS tasks
INNER JOIN external_mcp_operations AS operations
  ON operations.operation_id = tasks.operation_id
WHERE tasks.status IN ('planned', 'created', 'failed')
  AND COALESCE((
    SELECT CASE
      WHEN sessions.status = 'error' THEN 'error'
      WHEN sessions.status IN ('interrupted', 'stopped') THEN 'interrupted'
      ELSE COALESCE(
        turns.state,
        CASE
          WHEN tasks.status = 'failed' AND operations.status <> 'compensating'
            THEN 'completed'
          ELSE 'pending'
        END
      )
    END
    FROM projection_threads AS threads
    LEFT JOIN projection_thread_sessions AS sessions
      ON sessions.thread_id = threads.thread_id
    LEFT JOIN projection_turns AS turns
      ON turns.thread_id = threads.thread_id
     AND turns.turn_id = threads.latest_turn_id
    WHERE threads.thread_id = tasks.thread_id
    LIMIT 1
  ), CASE
    WHEN tasks.status = 'failed' AND operations.status <> 'compensating' THEN 'completed'
    ELSE 'pending'
  END) IN ('pending', 'running');

-- migration 77 ExternalMcpCompensatingCapacity
DROP VIEW IF EXISTS external_mcp_active_capacity_claims;
CREATE VIEW external_mcp_active_capacity_claims AS
SELECT operations.integration_id, operations.operation_id
FROM external_mcp_operations AS operations
WHERE operations.status IN ('reserved', 'dispatching', 'compensating')

UNION

SELECT tasks.integration_id, tasks.operation_id
FROM external_mcp_tasks AS tasks
INNER JOIN external_mcp_operations AS operations
  ON operations.operation_id = tasks.operation_id
WHERE tasks.status IN ('planned', 'created', 'failed')
  AND COALESCE((
    SELECT CASE
      WHEN sessions.status = 'error' THEN 'error'
      WHEN sessions.status IN ('interrupted', 'stopped') THEN 'interrupted'
      ELSE COALESCE(
        turns.state,
        CASE
          WHEN tasks.status = 'failed' AND operations.status <> 'compensating'
            THEN 'completed'
          ELSE 'pending'
        END
      )
    END
    FROM projection_threads AS threads
    LEFT JOIN projection_thread_sessions AS sessions
      ON sessions.thread_id = threads.thread_id
    LEFT JOIN projection_turns AS turns
      ON turns.thread_id = threads.thread_id
     AND turns.turn_id = threads.latest_turn_id
    WHERE threads.thread_id = tasks.thread_id
    LIMIT 1
  ), CASE
    WHEN tasks.status = 'failed' AND operations.status <> 'compensating' THEN 'completed'
    ELSE 'pending'
  END) IN ('pending', 'running');

-- migration 78 ExternalMcpLiveTurnCapacity
DROP VIEW IF EXISTS external_mcp_active_capacity_claims;
CREATE VIEW external_mcp_active_capacity_claims AS
SELECT operations.integration_id, operations.operation_id
FROM external_mcp_operations AS operations
WHERE operations.status IN ('reserved', 'dispatching', 'compensating')

UNION

SELECT tasks.integration_id, tasks.operation_id
FROM external_mcp_tasks AS tasks
INNER JOIN external_mcp_operations AS operations
  ON operations.operation_id = tasks.operation_id
WHERE tasks.status IN ('planned', 'created', 'failed')
  AND COALESCE((
    SELECT CASE
      WHEN turns.state IN ('pending', 'running') THEN turns.state
      WHEN sessions.status = 'error' THEN 'error'
      WHEN sessions.status IN ('interrupted', 'stopped') THEN 'interrupted'
      ELSE COALESCE(
        turns.state,
        CASE
          WHEN tasks.status = 'failed' AND operations.status <> 'compensating'
            THEN 'completed'
          ELSE 'pending'
        END
      )
    END
    FROM projection_threads AS threads
    LEFT JOIN projection_thread_sessions AS sessions
      ON sessions.thread_id = threads.thread_id
    LEFT JOIN projection_turns AS turns
      ON turns.thread_id = threads.thread_id
     AND turns.turn_id = threads.latest_turn_id
    WHERE threads.thread_id = tasks.thread_id
    LIMIT 1
  ), CASE
    WHEN tasks.status = 'failed' AND operations.status <> 'compensating' THEN 'completed'
    ELSE 'pending'
  END) IN ('pending', 'running');

-- migration 79 Spaces
CREATE TABLE IF NOT EXISTS projection_spaces (
  space_id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  icon TEXT NOT NULL,
  sort_order INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  deleted_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_projection_spaces_active_order
ON projection_spaces(deleted_at, sort_order, space_id);
-- add projection_projects space_id TEXT

CREATE INDEX IF NOT EXISTS idx_projection_projects_space_id
ON projection_projects(space_id);

-- migration 80 ExternalMcpProjectScope
-- add external_mcp_integrations project_scope TEXT NOT NULL DEFAULT 'selected' CHECK (project_scope IN ('all', 'selected'))


-- migration 81 AutomationProposals
-- add automation_definitions proposal_state TEXT CHECK (proposal_state IS NULL OR proposal_state IN ('pending', 'accepted', 'dismissed'))


-- migration 82 AutomationMemory
CREATE TABLE IF NOT EXISTS automation_memory (
  automation_id TEXT PRIMARY KEY,
  content TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  FOREIGN KEY (automation_id) REFERENCES automation_definitions(automation_id)
);

-- migration 83 AutomationHeartbeatEligibility
-- add automation_definitions heartbeat_cooldown_seconds INTEGER NOT NULL DEFAULT 60

-- add automation_runs deferred_until TEXT


-- migration 84 AutomationNotificationPolicy
-- add automation_definitions notification_policy TEXT CHECK ( notification_policy IS NULL OR notification_policy IN ('all', 'failed-runs-only') )


-- migration 85 AutomationSettings
CREATE TABLE IF NOT EXISTS automation_settings (
  setting_key TEXT PRIMARY KEY,
  setting_value TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

-- migration 86 NormalizeStudioThreadWorkspaces
-- add projection_threads working_directory TEXT

UPDATE projection_threads
SET working_directory = COALESCE(working_directory, worktree_path),
    env_mode = 'local',
    branch = NULL,
    worktree_path = NULL,
    associated_worktree_path = NULL,
    associated_worktree_branch = NULL,
    associated_worktree_ref = NULL,
    create_branch_flow_completed = 0
WHERE project_id IN (
  SELECT project_id
  FROM projection_projects
  WHERE kind = 'studio'
    AND deleted_at IS NULL
)
  AND (
    env_mode <> 'local'
    OR branch IS NOT NULL
    OR worktree_path IS NOT NULL
    OR associated_worktree_path IS NOT NULL
    OR associated_worktree_branch IS NOT NULL
    OR associated_worktree_ref IS NOT NULL
    OR create_branch_flow_completed <> 0
  );

-- migration 87 DropUnusedOrchestrationEventIndexes
DROP INDEX IF EXISTS idx_orch_events_command_id;
DROP INDEX IF EXISTS idx_orch_events_correlation_id;

-- migration 88 ProjectionThreadsSettledAt
-- add projection_threads settled_at TEXT


-- migration 89 RecoverRetentionHiddenThreads
UPDATE orchestration_events
SET event_type = 'thread.archived',
    payload_json = json_set(
      json_remove(payload_json, '$.deletedAt'),
      '$.archivedAt', json_extract(payload_json, '$.deletedAt'),
      '$.updatedAt', json_extract(payload_json, '$.deletedAt')
    )
WHERE event_type = 'thread.deleted'
  AND command_id LIKE 'thread-retention:%';
UPDATE projection_threads
SET archived_at = COALESCE(archived_at, deleted_at),
    deleted_at = NULL
WHERE deleted_at IS NOT NULL
  AND thread_id IN (
    SELECT stream_id
    FROM orchestration_events
    WHERE aggregate_kind = 'thread'
      AND event_type = 'thread.archived'
      AND command_id LIKE 'thread-retention:%'
  );

-- migration 90 ProjectionThreadMessageTextSegments
CREATE TABLE IF NOT EXISTS message_text_segments (
  thread_id TEXT NOT NULL,
  message_id TEXT NOT NULL,
  sequence INTEGER NOT NULL,
  started_at TEXT NOT NULL,
  ended_at TEXT NOT NULL,
  text TEXT NOT NULL,
  PRIMARY KEY (thread_id, message_id, sequence)
);

-- migration 91 AutomationFailureTolerance
-- add automation_definitions stop_after_consecutive_failures INTEGER CHECK ( stop_after_consecutive_failures IS NULL OR stop_after_consecutive_failures >= 1 )

UPDATE automation_definitions
SET stop_after_consecutive_failures = CASE stop_on_error
  WHEN 1 THEN 3
  ELSE NULL
END;
-- add automation_definitions consecutive_failure_count INTEGER NOT NULL DEFAULT 0

-- add automation_definitions disabled_reason TEXT CHECK ( disabled_reason IS NULL OR disabled_reason IN ('failures', 'max-iterations', 'completion', 'schedule', 'user') )

-- add automation_definitions disabled_at TEXT


-- migration 92 BackfillAutomationRunThreadSource
UPDATE orchestration_events
SET payload_json = json_set(payload_json, '$.creationSource', 'automation_run')
WHERE aggregate_kind = 'thread'
  AND event_type = 'thread.created'
  AND stream_id LIKE 'automation:automation-run:%:thread'
  AND json_extract(payload_json, '$.creationSource') IS NULL
  AND stream_id NOT IN (
    SELECT target_thread_id
    FROM automation_definitions
    WHERE target_thread_id IS NOT NULL
  );
UPDATE projection_threads
SET creation_source = 'automation_run'
WHERE creation_source IS NULL
  AND thread_id LIKE 'automation:automation-run:%:thread'
  AND thread_id NOT IN (
    SELECT target_thread_id
    FROM automation_definitions
    WHERE target_thread_id IS NOT NULL
  );

-- migration 93 BackfillMaxIterationsDisabledReason
UPDATE automation_definitions
SET disabled_reason = 'max-iterations'
WHERE enabled = 0
  AND archived_at IS NULL
  AND disabled_reason IS NULL
  AND max_iterations IS NOT NULL
  AND iteration_count >= max_iterations;

-- migration 94 ProjectionThreadsGoal
-- add projection_threads goal TEXT


-- migration 95 ProjectionThreadsGoalTiming
-- add projection_threads goal_started_at TEXT

-- add projection_threads goal_paused_at TEXT


-- migration 96 ProjectionThreadsGoalAchievements
-- add projection_threads goal_achievements_json TEXT


-- migration 97 ProjectionThreadsSidechatLifecycle
-- add projection_threads sidechat_last_activity_at TEXT

-- add projection_threads sidechat_expired_at TEXT

UPDATE projection_threads
SET sidechat_last_activity_at = COALESCE(sidechat_last_activity_at, updated_at, created_at)
WHERE sidechat_source_thread_id IS NOT NULL;

-- migration 98 MigrateKiloToOpenCode
UPDATE projection_threads
SET model_selection_json = CASE
  WHEN json_type(model_selection_json, '$.options.kilo') IS NOT NULL THEN
    json_set(
      model_selection_json,
      '$.provider', 'opencode',
      '$.options', json_extract(model_selection_json, '$.options.kilo')
    )
  ELSE json_set(model_selection_json, '$.provider', 'opencode')
END
WHERE json_extract(model_selection_json, '$.provider') = 'kilo';
UPDATE projection_threads
SET handoff_json = json_set(handoff_json, '$.sourceProvider', 'opencode')
WHERE json_extract(handoff_json, '$.sourceProvider') = 'kilo';
UPDATE projection_projects
SET default_model_selection_json = CASE
  WHEN json_type(default_model_selection_json, '$.options.kilo') IS NOT NULL THEN
    json_set(
      default_model_selection_json,
      '$.provider', 'opencode',
      '$.options', json_extract(default_model_selection_json, '$.options.kilo')
    )
  ELSE json_set(default_model_selection_json, '$.provider', 'opencode')
END
WHERE json_extract(default_model_selection_json, '$.provider') = 'kilo';
UPDATE projection_thread_sessions
SET provider_name = 'opencode'
WHERE provider_name = 'kilo';
UPDATE provider_session_runtime
SET provider_name = 'opencode'
WHERE provider_name = 'kilo';
UPDATE provider_session_runtime
SET adapter_key = 'opencode'
WHERE adapter_key = 'kilo';
UPDATE provider_session_runtime
SET runtime_payload_json = json_remove(runtime_payload_json, '$.providerOptions.kilo')
WHERE json_type(runtime_payload_json, '$.providerOptions.kilo') IS NOT NULL;
UPDATE provider_session_runtime
SET runtime_payload_json = CASE
  WHEN json_type(runtime_payload_json, '$.modelSelection.options.kilo') IS NOT NULL THEN
    json_set(
      runtime_payload_json,
      '$.modelSelection.provider', 'opencode',
      '$.modelSelection.options',
      json_extract(runtime_payload_json, '$.modelSelection.options.kilo')
    )
  ELSE json_set(runtime_payload_json, '$.modelSelection.provider', 'opencode')
END
WHERE json_extract(runtime_payload_json, '$.modelSelection.provider') = 'kilo';
UPDATE automation_definitions
SET provider_options_json = json_remove(provider_options_json, '$.kilo')
WHERE json_type(provider_options_json, '$.kilo') IS NOT NULL;
UPDATE automation_definitions
SET model_selection_json = CASE
  WHEN json_type(model_selection_json, '$.options.kilo') IS NOT NULL THEN
    json_set(
      model_selection_json,
      '$.provider', 'opencode',
      '$.options', json_extract(model_selection_json, '$.options.kilo')
    )
  ELSE json_set(model_selection_json, '$.provider', 'opencode')
END
WHERE json_extract(model_selection_json, '$.provider') = 'kilo';
UPDATE provider_runtime_events
SET event_json = json_set(event_json, '$.provider', 'opencode')
WHERE json_extract(event_json, '$.provider') = 'kilo';
UPDATE provider_runtime_events
SET event_json = json_set(event_json, '$.raw.source', 'opencode.sdk.event')
WHERE json_extract(event_json, '$.raw.source') = 'kilo.sdk.event';
UPDATE orchestration_events
SET payload_json = json_set(payload_json, '$.provider', 'opencode')
WHERE json_extract(payload_json, '$.provider') = 'kilo';
UPDATE orchestration_events
SET payload_json = json_set(payload_json, '$.providerName', 'opencode')
WHERE json_extract(payload_json, '$.providerName') = 'kilo';
UPDATE orchestration_events
SET payload_json = json_set(payload_json, '$.session.providerName', 'opencode')
WHERE json_extract(payload_json, '$.session.providerName') = 'kilo';
UPDATE orchestration_events
SET payload_json = json_set(payload_json, '$.activity.payload.provider', 'opencode')
WHERE json_extract(payload_json, '$.activity.payload.provider') = 'kilo';
UPDATE orchestration_events
SET payload_json = json_remove(payload_json, '$.providerOptions.kilo')
WHERE json_type(payload_json, '$.providerOptions.kilo') IS NOT NULL;
UPDATE orchestration_events
SET payload_json = CASE
  WHEN json_type(payload_json, '$.modelSelection.options.kilo') IS NOT NULL THEN
    json_set(
      payload_json,
      '$.modelSelection.provider', 'opencode',
      '$.modelSelection.options', json_extract(payload_json, '$.modelSelection.options.kilo')
    )
  ELSE json_set(payload_json, '$.modelSelection.provider', 'opencode')
END
WHERE json_extract(payload_json, '$.modelSelection.provider') = 'kilo';
UPDATE orchestration_events
SET payload_json = CASE
  WHEN json_type(payload_json, '$.defaultModelSelection.options.kilo') IS NOT NULL THEN
    json_set(
      payload_json,
      '$.defaultModelSelection.provider', 'opencode',
      '$.defaultModelSelection.options',
      json_extract(payload_json, '$.defaultModelSelection.options.kilo')
    )
  ELSE json_set(payload_json, '$.defaultModelSelection.provider', 'opencode')
END
WHERE json_extract(payload_json, '$.defaultModelSelection.provider') = 'kilo';
UPDATE orchestration_events
SET payload_json = json_set(payload_json, '$.handoff.sourceProvider', 'opencode')
WHERE json_extract(payload_json, '$.handoff.sourceProvider') = 'kilo';
UPDATE projection_thread_activities
SET payload_json = json_set(payload_json, '$.provider', 'opencode')
WHERE json_extract(payload_json, '$.provider') = 'kilo';
UPDATE profile_stats_deleted_turns
SET provider = 'opencode'
WHERE provider = 'kilo';
UPDATE profile_stats_deleted_tokens
SET provider = 'opencode'
WHERE provider = 'kilo';

-- migration 99 InvalidateProjectionThreadsCursor
DELETE FROM projection_state
WHERE projector = 'projection.threads';

-- migration 100 MessageTextChunks
-- add projection_thread_messages text_event_sequence INTEGER NOT NULL DEFAULT 0

-- add projection_thread_messages text_json TEXT

-- add message_text_segments text_json TEXT

CREATE TABLE IF NOT EXISTS message_text_chunks (
  thread_id TEXT NOT NULL,
  message_id TEXT NOT NULL,
  event_sequence INTEGER NOT NULL,
  segment_sequence INTEGER,
  text_json TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (thread_id, message_id, event_sequence),
  FOREIGN KEY (thread_id, message_id)
    REFERENCES projection_thread_messages(thread_id, message_id) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_message_text_chunks_segment ON message_text_chunks(thread_id, message_id, segment_sequence, event_sequence);

-- migration 101 RemoveTranscriptMarkers
UPDATE orchestration_events
SET event_type = 'thread.meta-updated',
    payload_json = json_object(
      'threadId', stream_id,
      'updatedAt', COALESCE(json_extract(payload_json, '$.updatedAt'), occurred_at)
    )
WHERE event_type IN (
  'thread.marker-added', 'thread.marker-removed',
  'thread.marker-done-set', 'thread.marker-label-set'
);
UPDATE orchestration_events
SET payload_json = json_remove(payload_json, '$.threadMarkers')
WHERE event_type = 'thread.meta-updated'
  AND json_type(payload_json, '$.threadMarkers') IS NOT NULL;
ALTER TABLE projection_threads DROP COLUMN thread_markers_json;

-- migration 102 ProjectionThreadMessagesTurnBoundary
-- add projection_thread_messages starts_new_turn INTEGER


-- migration 103 ClaudeTokenAccounting
-- add profile_stats_deleted_tokens token_accounting_version INTEGER

CREATE TABLE IF NOT EXISTS profile_stats_claude_legacy_usage (
  thread_id TEXT NOT NULL,
  turn_id TEXT NOT NULL,
  tokens INTEGER NOT NULL CHECK(tokens >= 0),
  PRIMARY KEY (thread_id, turn_id)
) WITHOUT ROWID;
INSERT OR IGNORE INTO profile_stats_claude_legacy_usage (thread_id, turn_id, tokens)
WITH claude_result_source AS (
  SELECT sequence, thread_id, turn_id,
    CASE WHEN json_valid(event_json) THEN event_json ELSE '{}' END AS event_json
  FROM provider_runtime_events
  WHERE event_type = 'turn.completed' AND turn_id IS NOT NULL
),
claude_result_ranked AS (
  SELECT thread_id, turn_id, event_json,
    ROW_NUMBER() OVER (PARTITION BY thread_id, turn_id ORDER BY sequence DESC) AS rank
  FROM claude_result_source
  WHERE json_extract(event_json, '$.provider') = 'claudeAgent'
    AND json_extract(event_json, '$.payload.tokenAccountingVersion') IS NULL
    AND json_type(event_json, '$.payload.usage') = 'object'
    AND (
      (json_type(event_json, '$.payload.usage.total_tokens') IN ('integer', 'real')
        AND json_extract(event_json, '$.payload.usage.total_tokens') >= 0)
      OR (json_type(event_json, '$.payload.usage.input_tokens') IN ('integer', 'real')
        AND json_extract(event_json, '$.payload.usage.input_tokens') >= 0)
      OR (json_type(event_json, '$.payload.usage.cache_creation_input_tokens') IN ('integer', 'real')
        AND json_extract(event_json, '$.payload.usage.cache_creation_input_tokens') >= 0)
      OR (json_type(event_json, '$.payload.usage.cache_read_input_tokens') IN ('integer', 'real')
        AND json_extract(event_json, '$.payload.usage.cache_read_input_tokens') >= 0)
      OR (json_type(event_json, '$.payload.usage.output_tokens') IN ('integer', 'real')
        AND json_extract(event_json, '$.payload.usage.output_tokens') >= 0)
    )
),
claude_result_tokens AS (
  SELECT thread_id, turn_id,
    CASE
      WHEN json_type(event_json, '$.payload.usage.total_tokens') IN ('integer', 'real')
        AND json_extract(event_json, '$.payload.usage.total_tokens') >= 0
        THEN json_extract(event_json, '$.payload.usage.total_tokens')
      WHEN (
        (json_type(event_json, '$.payload.usage.input_tokens') IN ('integer', 'real')
          AND json_extract(event_json, '$.payload.usage.input_tokens') >= 0)
        OR (json_type(event_json, '$.payload.usage.cache_creation_input_tokens') IN ('integer', 'real')
          AND json_extract(event_json, '$.payload.usage.cache_creation_input_tokens') >= 0)
        OR (json_type(event_json, '$.payload.usage.cache_read_input_tokens') IN ('integer', 'real')
          AND json_extract(event_json, '$.payload.usage.cache_read_input_tokens') >= 0)
        OR (json_type(event_json, '$.payload.usage.output_tokens') IN ('integer', 'real')
          AND json_extract(event_json, '$.payload.usage.output_tokens') >= 0)
      ) THEN
        CASE WHEN json_type(event_json, '$.payload.usage.input_tokens') IN ('integer', 'real')
            AND json_extract(event_json, '$.payload.usage.input_tokens') >= 0
          THEN json_extract(event_json, '$.payload.usage.input_tokens') ELSE 0 END
        + CASE WHEN json_type(event_json, '$.payload.usage.cache_creation_input_tokens') IN ('integer', 'real')
            AND json_extract(event_json, '$.payload.usage.cache_creation_input_tokens') >= 0
          THEN json_extract(event_json, '$.payload.usage.cache_creation_input_tokens') ELSE 0 END
        + CASE WHEN json_type(event_json, '$.payload.usage.cache_read_input_tokens') IN ('integer', 'real')
            AND json_extract(event_json, '$.payload.usage.cache_read_input_tokens') >= 0
          THEN json_extract(event_json, '$.payload.usage.cache_read_input_tokens') ELSE 0 END
        + CASE WHEN json_type(event_json, '$.payload.usage.output_tokens') IN ('integer', 'real')
            AND json_extract(event_json, '$.payload.usage.output_tokens') >= 0
          THEN json_extract(event_json, '$.payload.usage.output_tokens') ELSE 0 END
      ELSE NULL
    END AS tokens
  FROM claude_result_ranked
  WHERE rank = 1
)
SELECT thread_id, turn_id, CAST(tokens AS INTEGER)
FROM claude_result_tokens
WHERE tokens IS NOT NULL AND tokens >= 0;

-- migration 104 ProjectionThreadsClaudeCacheReview
-- add projection_threads claude_cache_review_json TEXT


-- migration 105 AsyncUserInput
-- add projection_thread_messages async_user_input_json TEXT


-- migration 106 ProjectImportOrigins
CREATE TABLE IF NOT EXISTS project_import_origins (
  source_key TEXT PRIMARY KEY NOT NULL,
  provider TEXT NOT NULL,
  source_home TEXT NOT NULL,
  external_id TEXT NOT NULL,
  project_id TEXT NOT NULL,
  thread_id TEXT NOT NULL UNIQUE,
  status TEXT NOT NULL CHECK (status IN ('pending', 'completed')),
  created_at TEXT NOT NULL,
  UNIQUE(provider, source_home, external_id)
);

-- migration 107 ProjectionThreadsHumanMessage
-- add projection_threads latest_human_message_at TEXT

UPDATE projection_threads
SET latest_human_message_at = (
  SELECT MAX(MAX(message.created_at, message.updated_at))
  FROM projection_thread_messages AS message
  WHERE message.thread_id = projection_threads.thread_id
    AND message.role = 'user'
    AND (message.dispatch_origin IS NULL OR message.dispatch_origin = 'user')
);

-- migration 108 GatewayCompletions
CREATE TABLE IF NOT EXISTS agent_gateway_completions (
  child_thread_id TEXT PRIMARY KEY,
  creator_thread_id TEXT NOT NULL,
  initial_message_id TEXT NOT NULL,
  result_json TEXT,
  delivery_state TEXT NOT NULL DEFAULT 'pending'
    CHECK (delivery_state IN ('pending', 'delivered', 'unavailable')),
  context_event_sequence INTEGER,
  context_consumed INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_gateway_completions_delivery
ON agent_gateway_completions(delivery_state, created_at);
CREATE INDEX IF NOT EXISTS idx_gateway_completions_context
ON agent_gateway_completions(creator_thread_id, context_consumed, context_event_sequence);

-- migration 109 ProjectAgent
-- add automation_definitions managed_by_project INTEGER NOT NULL DEFAULT 0

CREATE TABLE IF NOT EXISTS project_agent_configs (
  project_id TEXT PRIMARY KEY,
  coordinator_thread_id TEXT NOT NULL,
  coordinator_name TEXT NOT NULL,
  coordinator_model_selection_json TEXT NOT NULL,
  coordinator_provider_options_json TEXT,
  worker_routing_json TEXT,
  limits_json TEXT NOT NULL,
  capture_enabled INTEGER NOT NULL,
  enabled INTEGER NOT NULL,
  automation_id TEXT,
  revision INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  disabled_at TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_project_agent_configs_coordinator
ON project_agent_configs (coordinator_thread_id);
CREATE TABLE IF NOT EXISTS project_agent_goals (
  goal_id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  objective TEXT NOT NULL,
  authorization_source TEXT NOT NULL,
  scope_version INTEGER NOT NULL,
  acceptance_criteria TEXT,
  limits_json TEXT NOT NULL,
  status TEXT NOT NULL,
  continuation_count INTEGER NOT NULL,
  worker_creation_count INTEGER NOT NULL,
  authorized_at TEXT NOT NULL,
  revision INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  FOREIGN KEY (project_id) REFERENCES project_agent_configs(project_id)
);
CREATE INDEX IF NOT EXISTS idx_project_agent_goals_project
ON project_agent_goals (project_id, updated_at DESC, goal_id DESC);
CREATE UNIQUE INDEX IF NOT EXISTS idx_project_agent_goals_one_open
ON project_agent_goals (project_id)
WHERE status IN ('active', 'paused');
CREATE TABLE IF NOT EXISTS project_agent_tasks (
  task_id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  goal_id TEXT NOT NULL,
  title TEXT NOT NULL,
  description TEXT,
  acceptance_criteria TEXT,
  status TEXT NOT NULL,
  assigned_thread_id TEXT,
  repair_count INTEGER NOT NULL,
  archived_at TEXT,
  revision INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  FOREIGN KEY (goal_id) REFERENCES project_agent_goals(goal_id)
);
CREATE INDEX IF NOT EXISTS idx_project_agent_tasks_goal
ON project_agent_tasks (project_id, goal_id, created_at DESC, task_id DESC);
CREATE TABLE IF NOT EXISTS project_agent_task_dependencies (
  task_id TEXT NOT NULL,
  depends_on_task_id TEXT NOT NULL,
  project_id TEXT NOT NULL,
  PRIMARY KEY (task_id, depends_on_task_id)
);
CREATE TABLE IF NOT EXISTS project_agent_task_attempts (
  attempt_id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  task_id TEXT NOT NULL,
  worker_thread_id TEXT NOT NULL,
  gateway_operation_id TEXT,
  request_id TEXT NOT NULL,
  attempt_number INTEGER NOT NULL,
  outcome TEXT NOT NULL,
  error TEXT,
  created_at TEXT NOT NULL,
  finished_at TEXT,
  FOREIGN KEY (task_id) REFERENCES project_agent_tasks(task_id)
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_project_agent_attempts_request
ON project_agent_task_attempts (request_id);
CREATE INDEX IF NOT EXISTS idx_project_agent_attempts_task
ON project_agent_task_attempts (task_id, attempt_number DESC);
CREATE TABLE IF NOT EXISTS project_agent_evidence (
  evidence_id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  task_id TEXT,
  attempt_id TEXT,
  kind TEXT NOT NULL,
  classification TEXT NOT NULL,
  author_kind TEXT NOT NULL,
  author_thread_id TEXT,
  source_thread_id TEXT,
  source_message_id TEXT,
  source_turn_id TEXT,
  summary TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_project_agent_evidence_task
ON project_agent_evidence (project_id, task_id, created_at DESC);
CREATE TABLE IF NOT EXISTS project_agent_documents (
  revision_id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  logical_path TEXT NOT NULL,
  revision INTEGER NOT NULL,
  content TEXT NOT NULL,
  content_hash TEXT NOT NULL,
  author_kind TEXT NOT NULL,
  author_thread_id TEXT,
  sources_json TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_project_agent_documents_revision
ON project_agent_documents (project_id, logical_path, revision);
CREATE TABLE IF NOT EXISTS project_agent_document_heads (
  project_id TEXT NOT NULL,
  logical_path TEXT NOT NULL,
  revision INTEGER NOT NULL,
  content_hash TEXT NOT NULL,
  disk_hash TEXT,
  conflict_pending INTEGER NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (project_id, logical_path)
);
CREATE TABLE IF NOT EXISTS project_agent_activity (
  activity_id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  sequence INTEGER NOT NULL,
  kind TEXT NOT NULL,
  actor_kind TEXT NOT NULL,
  actor_thread_id TEXT,
  goal_id TEXT,
  task_id TEXT,
  source_json TEXT,
  summary TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_project_agent_activity_sequence
ON project_agent_activity (project_id, sequence);
CREATE INDEX IF NOT EXISTS idx_project_agent_activity_project
ON project_agent_activity (project_id, sequence DESC);
CREATE TABLE IF NOT EXISTS project_agent_digests (
  project_id TEXT PRIMARY KEY,
  summary TEXT NOT NULL,
  focus_items_json TEXT NOT NULL,
  coverage_from_sequence INTEGER NOT NULL,
  coverage_to_sequence INTEGER NOT NULL,
  historical_coverage TEXT NOT NULL,
  summarized_thread_count INTEGER NOT NULL,
  pending_thread_count INTEGER NOT NULL,
  generation_state TEXT NOT NULL,
  generated_at TEXT,
  last_good_at TEXT,
  last_error TEXT,
  pinned_focus_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS project_agent_event_inbox (
  inbox_id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  source_thread_id TEXT NOT NULL,
  source_event_id TEXT NOT NULL,
  event_type TEXT NOT NULL,
  task_id TEXT,
  eligible_wake INTEGER NOT NULL,
  created_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_project_agent_inbox_source
ON project_agent_event_inbox (source_event_id);
CREATE INDEX IF NOT EXISTS idx_project_agent_inbox_project
ON project_agent_event_inbox (project_id, created_at ASC, inbox_id ASC);
CREATE TABLE IF NOT EXISTS project_agent_cursors (
  project_id TEXT PRIMARY KEY,
  processed_through_inbox_id TEXT,
  frozen_from_inbox_id TEXT,
  frozen_to_inbox_id TEXT,
  coordinator_busy INTEGER NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS project_agent_thread_index (
  project_id TEXT NOT NULL,
  thread_id TEXT NOT NULL,
  excluded INTEGER NOT NULL,
  archived INTEGER NOT NULL,
  summary_status TEXT NOT NULL,
  last_updated_at TEXT,
  last_summarized_at TEXT,
  PRIMARY KEY (project_id, thread_id)
);
CREATE INDEX IF NOT EXISTS idx_project_agent_thread_index_updated
ON project_agent_thread_index (project_id, last_updated_at DESC);
CREATE TABLE IF NOT EXISTS project_agent_receipts (
  request_id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  operation TEXT NOT NULL,
  result_json TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_project_agent_receipts_project
ON project_agent_receipts (project_id, created_at DESC);

-- migration 110 Groups
-- add project_agent_configs goal TEXT

-- add project_agent_configs icon TEXT

-- add project_agent_configs auto_memory_enabled INTEGER NOT NULL DEFAULT 0

CREATE TABLE IF NOT EXISTS project_agent_linked_projects (
  project_id TEXT NOT NULL,
  linked_project_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (project_id, linked_project_id)
);
CREATE INDEX IF NOT EXISTS idx_project_agent_linked_projects_linked
ON project_agent_linked_projects (linked_project_id);

-- migration 111 GroupLibraryHosting
-- add project_agent_configs library_path TEXT

-- add project_agent_configs library_remote_url TEXT

-- add project_agent_configs library_push_on_change INTEGER NOT NULL DEFAULT 0


-- migration 112 CoordinatorAppearance
-- add project_agent_configs coordinator_icon TEXT

-- add project_agent_configs coordinator_color TEXT


-- migration 113 ProjectAgentWakeCursor
-- add project_agent_cursors processed_through_created_at TEXT

-- add project_agent_cursors coordinator_busy_since TEXT

UPDATE project_agent_cursors
SET processed_through_created_at = (
  SELECT created_at FROM project_agent_event_inbox
  WHERE project_agent_event_inbox.inbox_id = project_agent_cursors.processed_through_inbox_id
)
WHERE processed_through_inbox_id IS NOT NULL
  AND processed_through_created_at IS NULL;
UPDATE project_agent_cursors
SET coordinator_busy_since = updated_at
WHERE coordinator_busy = 1
  AND coordinator_busy_since IS NULL;

-- migration 114 ProjectAgentLifecycle
-- add project_agent_configs paused_at TEXT

-- add project_agent_configs archived_at TEXT

-- add project_agent_configs paused_automation_ids TEXT


-- migration 115 ProjectAgentManagedWorkers
CREATE TABLE IF NOT EXISTS project_agent_managed_workers (
  project_id TEXT NOT NULL,
  thread_id TEXT NOT NULL,
  batch_id TEXT NOT NULL,
  request_id TEXT NOT NULL,
  title TEXT NOT NULL,
  task_id TEXT,
  settled_at TEXT,
  settle_outcome TEXT,
  waiting_since TEXT,
  stuck_kind TEXT,
  stuck_since TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (project_id, thread_id)
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_project_agent_workers_thread
ON project_agent_managed_workers (thread_id);
CREATE INDEX IF NOT EXISTS idx_project_agent_workers_batch
ON project_agent_managed_workers (project_id, batch_id);

-- migration 116 ProjectAgentWorkerRecovery
-- add project_agent_managed_workers task_prompt TEXT

-- add project_agent_managed_workers recovery_episode TEXT

-- add project_agent_managed_workers recovery_step INTEGER NOT NULL DEFAULT 0

-- add project_agent_managed_workers nudge_at TEXT

-- add project_agent_managed_workers recoveries_used INTEGER NOT NULL DEFAULT 0

-- add project_agent_managed_workers needs_you INTEGER NOT NULL DEFAULT 0

-- add project_agent_managed_workers needs_you_at TEXT


-- migration 117 WorkerMonitoringLiveness
-- add projection_thread_sessions last_activity_at TEXT

-- add projection_thread_sessions last_progress_at TEXT

CREATE TABLE IF NOT EXISTS projection_thread_active_tools (
  thread_id TEXT NOT NULL,
  item_id TEXT NOT NULL,
  turn_id TEXT,
  started_at TEXT NOT NULL,
  started_event_id TEXT NOT NULL,
  PRIMARY KEY (thread_id, item_id)
);
-- add project_agent_managed_workers active_turn_origin TEXT

-- add project_agent_managed_workers active_turn_command_id TEXT

-- add project_agent_managed_workers result_summary TEXT

-- add project_agent_managed_workers result_at TEXT


-- migration 118 ProjectionThreadSessionProviderInstance
-- add projection_thread_sessions provider_instance_id TEXT

UPDATE projection_thread_sessions
SET provider_instance_id = COALESCE(
  (
    SELECT CASE
      WHEN typeof(json_extract(provider_session_runtime.runtime_payload_json, '$.providerInstanceId')) = 'text'
        AND length(trim(json_extract(provider_session_runtime.runtime_payload_json, '$.providerInstanceId'))) BETWEEN 1 AND 64
        AND trim(json_extract(provider_session_runtime.runtime_payload_json, '$.providerInstanceId')) GLOB '[A-Za-z]*'
        AND trim(json_extract(provider_session_runtime.runtime_payload_json, '$.providerInstanceId')) NOT GLOB '*[^A-Za-z0-9_-]*'
      THEN trim(json_extract(provider_session_runtime.runtime_payload_json, '$.providerInstanceId'))
    END
    FROM provider_session_runtime
    WHERE provider_session_runtime.thread_id = projection_thread_sessions.thread_id
      AND json_valid(provider_session_runtime.runtime_payload_json)
  ),
  (
    SELECT CASE
      WHEN typeof(json_extract(provider_session_runtime.runtime_payload_json, '$.modelSelection.instanceId')) = 'text'
        AND length(trim(json_extract(provider_session_runtime.runtime_payload_json, '$.modelSelection.instanceId'))) BETWEEN 1 AND 64
        AND trim(json_extract(provider_session_runtime.runtime_payload_json, '$.modelSelection.instanceId')) GLOB '[A-Za-z]*'
        AND trim(json_extract(provider_session_runtime.runtime_payload_json, '$.modelSelection.instanceId')) NOT GLOB '*[^A-Za-z0-9_-]*'
      THEN trim(json_extract(provider_session_runtime.runtime_payload_json, '$.modelSelection.instanceId'))
    END
    FROM provider_session_runtime
    WHERE provider_session_runtime.thread_id = projection_thread_sessions.thread_id
      AND json_valid(provider_session_runtime.runtime_payload_json)
  ),
  (
    SELECT CASE
      WHEN typeof(json_extract(projection_threads.model_selection_json, '$.instanceId')) = 'text'
        AND length(trim(json_extract(projection_threads.model_selection_json, '$.instanceId'))) BETWEEN 1 AND 64
        AND trim(json_extract(projection_threads.model_selection_json, '$.instanceId')) GLOB '[A-Za-z]*'
        AND trim(json_extract(projection_threads.model_selection_json, '$.instanceId')) NOT GLOB '*[^A-Za-z0-9_-]*'
      THEN trim(json_extract(projection_threads.model_selection_json, '$.instanceId'))
    END
    FROM projection_threads
    WHERE projection_threads.thread_id = projection_thread_sessions.thread_id
      AND json_valid(projection_threads.model_selection_json)
  ),
  CASE
    WHEN length(trim(provider_name)) BETWEEN 1 AND 64
      AND trim(provider_name) GLOB '[A-Za-z]*'
      AND trim(provider_name) NOT GLOB '*[^A-Za-z0-9_-]*'
    THEN trim(provider_name)
    ELSE 'codex'
  END
)
WHERE provider_instance_id IS NULL;
CREATE INDEX IF NOT EXISTS idx_projection_thread_sessions_provider_instance
ON projection_thread_sessions(provider_instance_id);

-- migration 119 ProviderSessionRuntimeInstanceId
-- add provider_session_runtime provider_instance_id TEXT

UPDATE provider_session_runtime
SET runtime_payload_json = json_remove(
  json_set(
    runtime_payload_json,
    '$.modelSelection.instanceId',
    json_extract(runtime_payload_json, '$.modelSelection.provider')
  ),
  '$.modelSelection.provider'
)
WHERE json_valid(runtime_payload_json)
  AND json_extract(runtime_payload_json, '$.modelSelection.provider') IS NOT NULL
  AND json_extract(runtime_payload_json, '$.modelSelection.instanceId') IS NULL
  AND typeof(json_extract(runtime_payload_json, '$.modelSelection.provider')) = 'text'
  AND length(trim(json_extract(runtime_payload_json, '$.modelSelection.provider'))) BETWEEN 1 AND 64
  AND trim(json_extract(runtime_payload_json, '$.modelSelection.provider')) GLOB '[A-Za-z]*'
  AND trim(json_extract(runtime_payload_json, '$.modelSelection.provider')) NOT GLOB '*[^A-Za-z0-9_-]*';
UPDATE provider_session_runtime
SET provider_instance_id = COALESCE(
  CASE
    WHEN json_valid(runtime_payload_json)
      AND typeof(json_extract(runtime_payload_json, '$.providerInstanceId')) = 'text'
      AND length(trim(json_extract(runtime_payload_json, '$.providerInstanceId'))) BETWEEN 1 AND 64
      AND trim(json_extract(runtime_payload_json, '$.providerInstanceId')) GLOB '[A-Za-z]*'
      AND trim(json_extract(runtime_payload_json, '$.providerInstanceId')) NOT GLOB '*[^A-Za-z0-9_-]*'
    THEN trim(json_extract(runtime_payload_json, '$.providerInstanceId'))
  END,
  CASE
    WHEN json_valid(runtime_payload_json)
      AND typeof(json_extract(runtime_payload_json, '$.modelSelection.instanceId')) = 'text'
      AND length(trim(json_extract(runtime_payload_json, '$.modelSelection.instanceId'))) BETWEEN 1 AND 64
      AND trim(json_extract(runtime_payload_json, '$.modelSelection.instanceId')) GLOB '[A-Za-z]*'
      AND trim(json_extract(runtime_payload_json, '$.modelSelection.instanceId')) NOT GLOB '*[^A-Za-z0-9_-]*'
    THEN trim(json_extract(runtime_payload_json, '$.modelSelection.instanceId'))
  END,
  CASE
    WHEN length(trim(provider_name)) BETWEEN 1 AND 64
      AND trim(provider_name) GLOB '[A-Za-z]*'
      AND trim(provider_name) NOT GLOB '*[^A-Za-z0-9_-]*'
    THEN trim(provider_name)
    ELSE 'codex'
  END
)
WHERE provider_instance_id IS NULL;
CREATE INDEX IF NOT EXISTS idx_provider_session_runtime_provider_instance
ON provider_session_runtime(provider_instance_id);

-- migration 120 ProfileStatsDeletedProviderInstances
-- add profile_stats_deleted_turns provider_instance_id TEXT

-- add profile_stats_deleted_tokens provider_instance_id TEXT

UPDATE profile_stats_deleted_turns
SET provider_instance_id = provider
WHERE provider_instance_id IS NULL;
UPDATE profile_stats_deleted_tokens
SET provider_instance_id = provider
WHERE provider_instance_id IS NULL;

-- migration 121 ClearAutomationDefinitionProviderOptions

-- migration 122 ClearAutomationRunProviderOptions

-- migration 123 ScrubOrchestrationEventProviderOptions
UPDATE orchestration_events
SET payload_json = json_remove(
  json_replace(
    payload_json,
    '$.providerOptions.codex.environment', json('{}'),
    '$.providerOptions.claudeAgent.environment', json('{}'),
    '$.providerOptions.cursor.environment', json('{}'),
    '$.providerOptions.devin.environment', json('{}'),
    '$.providerOptions.antigravity.environment', json('{}'),
    '$.providerOptions.grok.environment', json('{}'),
    '$.providerOptions.droid.environment', json('{}'),
    '$.providerOptions.opencode.environment', json('{}'),
    '$.providerOptions.pi.environment', json('{}')
  ),
  '$.providerOptions.opencode.serverPassword'
)
WHERE event_type IN (
  'thread.turn-queued',
  'thread.turn-start-requested',
  'thread.message-edit-resend-requested'
)
  AND json_valid(payload_json)
  AND json_type(payload_json, '$.providerOptions') = 'object';

-- migration 124 ProjectionTurnsPendingMessageIndex
CREATE INDEX IF NOT EXISTS idx_projection_turns_pending_message
ON projection_turns(thread_id, pending_message_id);

-- migration 125 Todos
CREATE TABLE IF NOT EXISTS todos (
  todo_id TEXT PRIMARY KEY,
  title TEXT NOT NULL,
  notes TEXT NOT NULL DEFAULT '',
  priority TEXT NOT NULL DEFAULT 'none'
    CHECK (priority IN ('none', 'low', 'medium', 'high', 'urgent')),
  project_id TEXT,
  due_date TEXT,
  thread_id TEXT,
  delegation_base_turn_id TEXT,
  linked_at TEXT,
  completed_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_todos_created_at ON todos(created_at);
CREATE UNIQUE INDEX IF NOT EXISTS idx_todos_open_thread
ON todos(thread_id) WHERE thread_id IS NOT NULL AND completed_at IS NULL;

-- migration 126 ProjectionThreadsSidechatContext
-- add projection_threads sidechat_context_json TEXT


-- migration 127 ProjectImportHistory
CREATE TABLE IF NOT EXISTS project_import_history (
  thread_id TEXT NOT NULL,
  revision INTEGER NOT NULL,
  state_json TEXT NOT NULL,
  PRIMARY KEY (thread_id, revision)
);

-- migration 128 HubWork
CREATE TABLE IF NOT EXISTS project_agent_work_items (
  sequence INTEGER PRIMARY KEY AUTOINCREMENT,
  work_item_id TEXT NOT NULL UNIQUE,
  project_id TEXT NOT NULL,
  scope_key TEXT NOT NULL,
  task_index INTEGER NOT NULL,
  state TEXT NOT NULL,
  worker_thread_id TEXT,
  slot_held INTEGER NOT NULL DEFAULT 0,
  revision INTEGER NOT NULL,
  record_json TEXT NOT NULL,
  UNIQUE (project_id, scope_key, task_index)
);
CREATE INDEX IF NOT EXISTS idx_project_agent_work_queue
ON project_agent_work_items (project_id, state, sequence);
CREATE UNIQUE INDEX IF NOT EXISTS idx_project_agent_work_worker
ON project_agent_work_items (worker_thread_id)
WHERE worker_thread_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS project_agent_work_requests (
  project_id TEXT NOT NULL,
  request_id TEXT NOT NULL,
  scope_key TEXT NOT NULL,
  fingerprint TEXT NOT NULL,
  PRIMARY KEY (project_id, request_id)
);
INSERT OR IGNORE INTO project_agent_work_requests (project_id, request_id, scope_key, fingerprint)
SELECT project_id, json_extract(record_json, '$.requestId'), scope_key,
  json_extract(record_json, '$.fingerprint')
FROM project_agent_work_items
ORDER BY sequence;

-- migration 129 ProjectionThreadsSnooze
-- add projection_threads snoozed_until TEXT

-- add projection_threads snooze_reminder_at TEXT


-- migration 130 PullRequestAutoFix
CREATE TABLE IF NOT EXISTS pull_request_auto_fix (
  thread_id TEXT NOT NULL,
  pull_request_url TEXT NOT NULL,
  requested_pull_request_url TEXT,
  status TEXT NOT NULL,
  pause_reason TEXT,
  attempts INTEGER NOT NULL DEFAULT 0,
  last_handled_head_sha TEXT,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (thread_id, pull_request_url)
);
-- add pull_request_auto_fix requested_pull_request_url TEXT

CREATE UNIQUE INDEX IF NOT EXISTS pull_request_auto_fix_active_owner
ON pull_request_auto_fix (pull_request_url) WHERE status <> 'paused';

-- migration 131 ProjectSourceFolders
-- add projection_projects additional_folders_json TEXT NOT NULL DEFAULT '[]'


-- migration 132 ExternalMcpTurnCapacityRecovery
DROP VIEW IF EXISTS external_mcp_active_capacity_claims;
CREATE VIEW external_mcp_active_capacity_claims AS
SELECT operations.integration_id, operations.operation_id
FROM external_mcp_operations AS operations
WHERE operations.status IN ('reserved', 'dispatching', 'compensating')

UNION

SELECT tasks.integration_id, tasks.operation_id
FROM external_mcp_tasks AS tasks
INNER JOIN external_mcp_operations AS operations
  ON operations.operation_id = tasks.operation_id
WHERE tasks.status IN ('planned', 'created', 'failed')
  AND COALESCE((
    SELECT CASE
      WHEN turns.state IN ('pending', 'running') THEN turns.state
      WHEN sessions.status = 'error' THEN 'error'
      WHEN sessions.status IN ('interrupted', 'stopped') THEN 'interrupted'
      WHEN EXISTS (
        SELECT 1
        FROM projection_turns AS pending_turns
        WHERE pending_turns.thread_id = threads.thread_id
          AND pending_turns.turn_id IS NULL
          AND pending_turns.state = 'pending'
          AND pending_turns.pending_message_id IS NOT NULL
          AND pending_turns.checkpoint_turn_count IS NULL
          AND (turns.requested_at IS NULL OR pending_turns.requested_at >= turns.requested_at)
      ) THEN 'pending'
      ELSE COALESCE(
        turns.state,
        CASE
          WHEN tasks.status = 'failed' AND operations.status <> 'compensating'
            THEN 'completed'
          ELSE 'pending'
        END
      )
    END
    FROM projection_threads AS threads
    LEFT JOIN projection_thread_sessions AS sessions
      ON sessions.thread_id = threads.thread_id
    LEFT JOIN projection_turns AS turns
      ON turns.thread_id = threads.thread_id
     AND turns.turn_id = COALESCE(
       threads.latest_turn_id,
       (
         SELECT latest.turn_id
         FROM projection_turns AS latest
         WHERE latest.thread_id = threads.thread_id
           AND latest.turn_id IS NOT NULL
         ORDER BY latest.requested_at DESC, latest.turn_id DESC
         LIMIT 1
       )
     )
    WHERE threads.thread_id = tasks.thread_id
    LIMIT 1
  ), CASE
    WHEN tasks.status = 'failed' AND operations.status <> 'compensating' THEN 'completed'
    ELSE 'pending'
  END) IN ('pending', 'running');

-- migration 133 ProjectionTurnsWorkspaceInitialization
-- add projection_turns started_without_git_workspace INTEGER NOT NULL DEFAULT 0


-- migration 134 ProjectionThreadsForkSourceMessage
-- add projection_threads fork_source_message_id TEXT


-- migration 135 ProjectionMessageTurnActivityIndex
CREATE INDEX IF NOT EXISTS idx_projection_thread_messages_turn_activity
ON projection_thread_messages(thread_id, turn_id, updated_at);

-- migration 136 Ledger
CREATE TABLE IF NOT EXISTS ledger_events (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,
  ts TEXT NOT NULL,
  kind TEXT NOT NULL,
  actor TEXT NOT NULL,
  flow_id TEXT,
  node_id TEXT,
  payload_json TEXT NOT NULL,
  prev_hash TEXT NOT NULL,
  hash TEXT NOT NULL UNIQUE,
  sig TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_ledger_events_flow
ON ledger_events (flow_id, seq)
WHERE flow_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS ledger_handles (
  handle TEXT PRIMARY KEY,
  sha256 TEXT NOT NULL UNIQUE,
  size INTEGER NOT NULL,
  mime TEXT NOT NULL,
  provenance TEXT NOT NULL,
  taint TEXT NOT NULL,
  created_by TEXT NOT NULL,
  created_at TEXT NOT NULL,
  blob BLOB NOT NULL
);

-- migration 137 FlowRuns
CREATE TABLE IF NOT EXISTS flow_runs (
  flow_id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  status TEXT NOT NULL,
  revision INTEGER NOT NULL,
  record_json TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_flow_runs_project
ON flow_runs (project_id, created_at);
CREATE TABLE IF NOT EXISTS flow_nodes (
  flow_id TEXT NOT NULL,
  node_id TEXT NOT NULL,
  status TEXT NOT NULL,
  thread_id TEXT,
  revision INTEGER NOT NULL,
  record_json TEXT NOT NULL,
  PRIMARY KEY (flow_id, node_id)
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_flow_nodes_thread
ON flow_nodes (thread_id)
WHERE thread_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS flow_edge_approvals (
  flow_id TEXT NOT NULL,
  edge_key TEXT NOT NULL,
  approved_by TEXT NOT NULL,
  approved_at TEXT NOT NULL,
  PRIMARY KEY (flow_id, edge_key)
);

-- migration 138 SapMessages
CREATE TABLE IF NOT EXISTS sap_messages (
  message_id TEXT PRIMARY KEY,
  flow_id TEXT NOT NULL,
  to_node TEXT NOT NULL,
  state TEXT NOT NULL,
  loop_hash TEXT NOT NULL,
  created_at TEXT NOT NULL,
  record_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sap_messages_flow ON sap_messages (flow_id, created_at);

-- migration 139 Aegis
CREATE TABLE IF NOT EXISTS aegis_alerts (
  alert_id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  state TEXT NOT NULL,
  created_at TEXT NOT NULL,
  record_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_aegis_alerts_state ON aegis_alerts (state, created_at);
CREATE TABLE IF NOT EXISTS aegis_settings (
  setting_key TEXT PRIMARY KEY,
  value_json TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

-- migration 140 Hibernation
CREATE TABLE IF NOT EXISTS economy_hibernation (
  thread_id TEXT PRIMARY KEY,
  provider TEXT NOT NULL,
  reason TEXT NOT NULL,
  hibernated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS economy_settings (
  setting_key TEXT PRIMARY KEY,
  value_json TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

-- migration 141 CyberSecurity
CREATE TABLE IF NOT EXISTS cyber_security_assessments (
  assessment_id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  flow_id TEXT,
  verdict TEXT NOT NULL,
  threshold TEXT NOT NULL,
  inventory_json TEXT NOT NULL,
  categories_json TEXT NOT NULL,
  error TEXT,
  started_at TEXT NOT NULL,
  finished_at TEXT,
  ingested INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_cyber_security_assessments_project
ON cyber_security_assessments (project_id, started_at);
CREATE TABLE IF NOT EXISTS cyber_security_findings (
  finding_id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  assessment_id TEXT NOT NULL,
  title TEXT NOT NULL,
  severity TEXT NOT NULL,
  category TEXT NOT NULL,
  file TEXT,
  line INTEGER,
  detail TEXT NOT NULL,
  fix TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'open',
  fix_thread_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cyber_security_findings_project
ON cyber_security_findings (project_id, assessment_id);

-- migration 142 CyberSecurityScanners
-- add cyber_security_findings source TEXT NOT NULL DEFAULT 'review'

CREATE TABLE IF NOT EXISTS cyber_security_scanner_runs (
  assessment_id TEXT NOT NULL,
  scanner_id TEXT NOT NULL,
  status TEXT NOT NULL,
  summary TEXT NOT NULL DEFAULT '',
  finding_count INTEGER NOT NULL DEFAULT 0,
  started_at TEXT,
  finished_at TEXT,
  PRIMARY KEY (assessment_id, scanner_id)
);
-- add cyber_security_scanner_runs attention TEXT


-- migration 143 CyberSecurityPartialRuns
-- add cyber_security_assessments steps_json TEXT


-- migration 144 ClientOwnership
-- add projection_projects owner_client_id TEXT

-- add projection_spaces owner_client_id TEXT

-- add todos owner_client_id TEXT


-- migration 145 PerformanceIndexes
CREATE INDEX IF NOT EXISTS idx_projection_turns_thread_latest
ON projection_turns(thread_id, requested_at DESC, turn_id DESC)
WHERE turn_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_projection_turns_requested_at
ON projection_turns(requested_at)
WHERE turn_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_projection_turns_started_at
ON projection_turns(started_at)
WHERE turn_id IS NOT NULL AND started_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_projection_turns_completed_at
ON projection_turns(completed_at)
WHERE turn_id IS NOT NULL AND completed_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_provider_runtime_events_checkpoint_relevant
ON provider_runtime_events(thread_id, event_type, sequence)
WHERE event_type IN ('turn.started', 'turn.completed', 'item.completed');
