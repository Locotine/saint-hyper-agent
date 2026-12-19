-- Port of profileStats.ts tokenDeltaCtes at 5061638e78. Compute deltas before filtering the window.
WITH
    turn_model AS (

    SELECT
      pt.thread_id AS thread_id,
      pt.turn_id AS turn_id,
      MAX(json_extract(e.payload_json, '$.modelSelection.provider')) AS provider,
      MAX(COALESCE(
        json_extract(e.payload_json, '$.modelSelection.instanceId'),
        json_extract(e.payload_json, '$.modelSelection.provider')
      )) AS instanceId,
      MAX(json_extract(e.payload_json, '$.modelSelection.model')) AS model
    FROM orchestration_events e
    JOIN projection_turns pt
      ON pt.thread_id = json_extract(e.payload_json, '$.threadId')
     AND pt.pending_message_id = json_extract(e.payload_json, '$.messageId')
    WHERE e.event_type = 'thread.turn-start-requested'

      AND pt.turn_id IS NOT NULL
      AND json_type(e.payload_json, '$.modelSelection') = 'object'
    GROUP BY pt.thread_id, pt.turn_id

    ),

    claude_completed_source AS (
      SELECT
        a.thread_id,
        a.turn_id,
        a.activity_id,
        a.sequence,
        a.created_at,
        CASE WHEN json_valid(a.payload_json) THEN a.payload_json ELSE '{}' END AS payload_json
      FROM projection_thread_activities a
      WHERE a.kind = 'turn.completed' AND a.turn_id IS NOT NULL

    ),
    -- Query identity is stable across repeated hooks and independent of reused
    -- ownership generations. Legacy rows fall back to known native ownership;
    -- observation timestamps never imply a new process.
    claude_request_observations AS (
      SELECT
        a.thread_id,
        a.turn_id,
        a.created_at,
        a.sequence,
        a.activity_id,
        json_extract(a.payload_json, '$.claudeCache.lifecycleGeneration') AS lifecycle_generation,
        CASE WHEN json_type(a.payload_json, '$.claudeCache.processId') = 'text'
          THEN NULLIF(json_extract(a.payload_json, '$.claudeCache.processId'), '')
        END AS process_id,
        json_extract(a.payload_json, '$.claudeCache.nativeSessionId') AS native_session_id,
        COALESCE(
          json_extract(a.payload_json, '$.claudeCache.lastRequest.messageId'),
          a.activity_id
        ) AS message_id,
        CASE WHEN json_type(a.payload_json, '$.claudeCache.lastRequest.cacheReadInputTokens') IN ('integer', 'real')
      AND json_extract(a.payload_json, '$.claudeCache.lastRequest.cacheReadInputTokens') >= 0
      THEN json_extract(a.payload_json, '$.claudeCache.lastRequest.cacheReadInputTokens') ELSE 0 END AS cache_read_tokens
      FROM projection_thread_activities a
      WHERE a.kind = 'context-window.updated'

        AND json_valid(a.payload_json)
        AND json_type(a.payload_json, '$.claudeCache') = 'object'
    ),
    claude_request_source AS (
      SELECT r.*,
        COALESCE('process:' || process_id, 'legacy:' || lifecycle_generation)
          || ':' || COALESCE(native_session_id, '') AS generation
      FROM claude_request_observations r
    ),
    -- Later rows repeat a response's request (output updates, the settled
    -- result), so each response counts once, in the turn that first showed it.
    claude_turn_requests AS (
      SELECT
        thread_id,
        turn_id,
        MIN(generation) AS generation,
        MIN(native_session_id) AS native_session_id,
        SUM(cache_read_tokens) AS cache_read_tokens
      FROM (
        SELECT r.*,
          ROW_NUMBER() OVER (
            PARTITION BY r.thread_id, r.message_id ORDER BY r.created_at ASC
          ) AS response_rank
        FROM claude_request_source r
      )
      WHERE response_rank = 1 AND turn_id IS NOT NULL
      GROUP BY thread_id, turn_id
    ),
    claude_generation_starts AS (
      SELECT thread_id, native_session_id, generation, MIN(created_at) AS started_at
      FROM claude_request_source
      WHERE generation IS NOT NULL AND native_session_id IS NOT NULL
      GROUP BY thread_id, native_session_id, generation
    ),
    -- Claude Code restores a resumed session's saved usage totals into the
    -- first result of each new process, so that result's modelUsage spans
    -- earlier turns. Results written before Saint withheld it still carry it:
    -- find the first turn of every process that resumed an earlier one.
    claude_generation_turns AS (
      SELECT c.thread_id, c.turn_id, t.generation, t.native_session_id,
        MIN(c.created_at) AS completed_at
      FROM claude_completed_source c
      JOIN claude_turn_requests t ON t.thread_id = c.thread_id AND t.turn_id = c.turn_id
      WHERE t.generation IS NOT NULL AND t.native_session_id IS NOT NULL
      GROUP BY c.thread_id, c.turn_id, t.generation, t.native_session_id
    ),
    claude_resumed_first_turns AS (
      SELECT g.thread_id, g.turn_id
      FROM (
        SELECT thread_id, turn_id, generation, native_session_id,
          ROW_NUMBER() OVER (
            PARTITION BY thread_id, native_session_id, generation ORDER BY completed_at ASC, turn_id ASC
          ) AS generation_rank
        FROM claude_generation_turns
      ) g
      JOIN claude_generation_starts current_generation
        ON current_generation.thread_id = g.thread_id
       AND current_generation.native_session_id = g.native_session_id
       AND current_generation.generation = g.generation
      WHERE g.generation_rank = 1
        AND EXISTS (
          SELECT 1
          FROM claude_generation_starts earlier
          WHERE earlier.thread_id = current_generation.thread_id
            AND earlier.native_session_id = current_generation.native_session_id
            AND earlier.started_at < current_generation.started_at
        )
    ),
    -- A versioned result's modelUsage covers every request its process made
    -- since the previous result, subagents included. A withheld result (one
    -- that opened a resumed process) or an unusable breakdown still closes
    -- that span, but the parent does not count it.
    claude_settled_results AS (
      SELECT c.thread_id, c.activity_id, c.sequence, c.created_at, t.generation,
        ROW_NUMBER() OVER (
          PARTITION BY c.thread_id ORDER BY c.created_at, c.sequence, c.activity_id
        ) AS settlement_index,
        CASE WHEN resumed.turn_id IS NULL
          AND json_extract(c.payload_json, '$.tokenAccountingVersion') = 1
          AND json_type(c.payload_json, '$.modelUsage') = 'object'
          AND EXISTS (
            SELECT 1 FROM json_each(json_extract(c.payload_json, '$.modelUsage')) m
            WHERE m.type = 'object' AND CASE
    -- Private builds of this PR briefly stored a compact form whose
    -- inputTokens already included cache reads/writes. Its explicit
    -- total is authoritative so those cache subsets are not added twice.
    WHEN json_type(m.value, '$.totalTokens') IN ('integer', 'real')
      AND json_extract(m.value, '$.totalTokens') > 0
    THEN json_extract(m.value, '$.totalTokens')
    -- The SDK modelUsage shape has no totalTokens. Its inputTokens is
    -- uncached input, so all four disjoint counters form the total.
    ELSE CASE WHEN json_type(m.value, '$.inputTokens') IN ('integer', 'real')
      AND json_extract(m.value, '$.inputTokens') >= 0
      THEN json_extract(m.value, '$.inputTokens') ELSE 0 END + CASE WHEN json_type(m.value, '$.cacheReadInputTokens') IN ('integer', 'real')
      AND json_extract(m.value, '$.cacheReadInputTokens') >= 0
      THEN json_extract(m.value, '$.cacheReadInputTokens') ELSE 0 END
      + CASE WHEN json_type(m.value, '$.cacheCreationInputTokens') IN ('integer', 'real')
      AND json_extract(m.value, '$.cacheCreationInputTokens') >= 0
      THEN json_extract(m.value, '$.cacheCreationInputTokens') ELSE 0 END + CASE WHEN json_type(m.value, '$.outputTokens') IN ('integer', 'real')
      AND json_extract(m.value, '$.outputTokens') >= 0
      THEN json_extract(m.value, '$.outputTokens') ELSE 0 END
  END > 0
          )
          THEN 1 ELSE 0
        END AS trusted
      FROM claude_completed_source c
      LEFT JOIN claude_turn_requests t ON t.thread_id = c.thread_id AND t.turn_id = c.turn_id
      LEFT JOIN claude_resumed_first_turns resumed
        ON resumed.thread_id = c.thread_id AND resumed.turn_id = c.turn_id
      -- Every actual result closes its span, even without trusted usage. Older
      -- completions without a marker are ambiguous; do not attribute their
      -- children to a later result. Explicitly resultless UI turns do not close it.
      WHERE json_extract(c.payload_json, '$.claudeResultObserved') IS NOT 0
    ),
    -- Assign the latest process preceding each child on an ordered timeline.
    -- Joining children to all previous process starts also grows quadratically
    -- for long histories with frequent restarts.
    claude_ordered_processes AS (
      SELECT thread_id, generation, started_at,
        ROW_NUMBER() OVER (
          PARTITION BY thread_id ORDER BY started_at, generation, native_session_id
        ) AS process_index
      FROM claude_generation_starts
    ),
    claude_process_timeline AS (
      SELECT thread_id, started_at AS created_at, NULL AS activity_id,
        0 AS is_child, process_index
      FROM claude_ordered_processes
      UNION ALL
      SELECT th.parent_thread_id, child.created_at, child.activity_id, 1, NULL
      FROM claude_completed_source child
      JOIN projection_threads th ON th.thread_id = child.thread_id
      WHERE th.creation_source = 'provider_native' AND th.parent_thread_id IS NOT NULL
    ),
    claude_process_assignments AS (
      SELECT *, MAX(process_index) OVER (
        PARTITION BY thread_id ORDER BY created_at, is_child, activity_id
        ROWS UNBOUNDED PRECEDING
      ) AS parent_process
      FROM claude_process_timeline
    ),
    claude_child_turns AS (
      SELECT child.activity_id, child.created_at, child.thread_id AS parent_thread_id,
        process.generation AS parent_generation
      FROM claude_process_assignments child
      LEFT JOIN claude_ordered_processes process
        ON process.thread_id = child.thread_id AND process.process_index = child.parent_process
      WHERE child.is_child = 1
    ),
    -- Merge children and results into one ordered timeline instead of joining
    -- every child to every future result. At equal timestamps a child precedes
    -- results; sequence and id retain the previous result tie-breaking order.
    claude_settlement_timeline AS (
      SELECT parent_thread_id AS thread_id, activity_id, created_at,
        NULL AS sequence, 0 AS is_result, NULL AS settlement_index, parent_generation
      FROM claude_child_turns
      UNION ALL
      SELECT thread_id, activity_id, created_at, sequence, 1, settlement_index, NULL
      FROM claude_settled_results
    ),
    claude_next_settlements AS (
      SELECT *, MIN(settlement_index) OVER (
        PARTITION BY thread_id ORDER BY created_at, is_result, sequence, activity_id
        ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING
      ) AS next_settlement
      FROM claude_settlement_timeline
    ),
    -- A subagent counts through its next parent result only when that result
    -- actually retained usage from the process in which the subagent ran.
    claude_children_in_parent AS (
      SELECT child.activity_id
      FROM claude_next_settlements child
      JOIN claude_settled_results settled
        ON settled.thread_id = child.thread_id
       AND settled.settlement_index = child.next_settlement
      WHERE child.is_result = 0 AND settled.trusted = 1
        AND (child.parent_generation IS NULL OR settled.generation IS NULL
          OR settled.generation = child.parent_generation)
    ),
    claude_completed_ranked AS (
      SELECT a.thread_id, a.turn_id, a.activity_id, a.created_at, a.payload_json,
        COALESCE(tm.model, CASE WHEN json_valid(th.model_selection_json)
          AND (json_extract(a.payload_json, '$.provider') IS NULL
            OR json_extract(a.payload_json, '$.provider') = json_extract(th.model_selection_json, '$.provider'))
          THEN json_extract(th.model_selection_json, '$.model') END, 'unknown') AS model,
        pm.dispatch_origin,
        ROW_NUMBER() OVER (
          PARTITION BY a.thread_id, a.turn_id
          ORDER BY a.sequence DESC, a.created_at DESC, a.activity_id DESC
        ) AS rank
      FROM claude_completed_source a
      JOIN projection_threads th ON th.thread_id = a.thread_id
      LEFT JOIN turn_model tm ON tm.thread_id = a.thread_id AND tm.turn_id = a.turn_id
      LEFT JOIN projection_turns pt ON pt.thread_id = a.thread_id AND pt.turn_id = a.turn_id
      LEFT JOIN projection_thread_messages pm
        ON pm.thread_id = pt.thread_id AND pm.message_id = pt.pending_message_id
      -- A subagent counts on its own only when no parent result counted it,
      -- e.g. after an interrupted, result-less, or withheld parent result.
      WHERE NOT EXISTS (
          SELECT 1 FROM claude_children_in_parent counted WHERE counted.activity_id = a.activity_id
        )

        AND COALESCE(
          json_extract(a.payload_json, '$.provider'), tm.provider,
          CASE WHEN json_valid(th.model_selection_json)
            THEN json_extract(th.model_selection_json, '$.provider') END
        ) = 'claudeAgent'
    ),
    claude_completed AS (
      SELECT c.*,
        CASE WHEN json_extract(payload_json, '$.tokenAccountingVersion') = 1
          AND json_type(payload_json, '$.modelUsage') = 'object'
          AND resumed.turn_id IS NULL
          THEN json_extract(payload_json, '$.modelUsage') END AS models,
        CASE WHEN json_extract(payload_json, '$.tokenAccountingVersion') = 1
          AND json_type(payload_json, '$.mainLoopTokens') IN ('integer', 'real')
          AND json_extract(payload_json, '$.mainLoopTokens') >= 0
          THEN CAST(json_extract(payload_json, '$.mainLoopTokens') AS INTEGER)
          ELSE legacy.tokens
        END AS main_tokens,
        CASE WHEN json_extract(payload_json, '$.tokenAccountingVersion') = 1
          AND json_type(payload_json, '$.mainLoopCacheReadTokens') IN ('integer', 'real')
          AND json_extract(payload_json, '$.mainLoopCacheReadTokens') >= 0
          THEN CAST(json_extract(payload_json, '$.mainLoopCacheReadTokens') AS INTEGER)
        END AS main_cache_read_tokens,
        requests.cache_read_tokens AS request_cache_read_tokens
      FROM claude_completed_ranked c
      LEFT JOIN profile_stats_claude_legacy_usage legacy
        ON legacy.thread_id = c.thread_id AND legacy.turn_id = c.turn_id
      LEFT JOIN claude_resumed_first_turns resumed
        ON resumed.thread_id = c.thread_id AND resumed.turn_id = c.turn_id
      LEFT JOIN claude_turn_requests requests
        ON requests.thread_id = c.thread_id AND requests.turn_id = c.turn_id
      WHERE rank = 1
    ),
    claude_model_usage_entries AS (
      SELECT c.activity_id, c.thread_id, c.turn_id, c.created_at, c.dispatch_origin,
        c.model AS fallback_model,
        m.key AS model,
        CASE WHEN json_valid(m.value) THEN
          CASE WHEN json_type(m.value) = 'object' THEN m.value ELSE '{}' END
        ELSE '{}' END AS usage
      FROM claude_completed c, json_each(c.models) m
    ),
    claude_model_token_candidates AS (
      SELECT activity_id, thread_id, turn_id, created_at, dispatch_origin,
        COALESCE(NULLIF(TRIM(CAST(model AS TEXT)), ''), fallback_model) AS model,
        CAST(CASE
    -- Private builds of this PR briefly stored a compact form whose
    -- inputTokens already included cache reads/writes. Its explicit
    -- total is authoritative so those cache subsets are not added twice.
    WHEN json_type(usage, '$.totalTokens') IN ('integer', 'real')
      AND json_extract(usage, '$.totalTokens') > 0
    THEN json_extract(usage, '$.totalTokens')
    -- The SDK modelUsage shape has no totalTokens. Its inputTokens is
    -- uncached input, so all four disjoint counters form the total.
    ELSE CASE WHEN json_type(usage, '$.inputTokens') IN ('integer', 'real')
      AND json_extract(usage, '$.inputTokens') >= 0
      THEN json_extract(usage, '$.inputTokens') ELSE 0 END + CASE WHEN json_type(usage, '$.cacheReadInputTokens') IN ('integer', 'real')
      AND json_extract(usage, '$.cacheReadInputTokens') >= 0
      THEN json_extract(usage, '$.cacheReadInputTokens') ELSE 0 END
      + CASE WHEN json_type(usage, '$.cacheCreationInputTokens') IN ('integer', 'real')
      AND json_extract(usage, '$.cacheCreationInputTokens') >= 0
      THEN json_extract(usage, '$.cacheCreationInputTokens') ELSE 0 END + CASE WHEN json_type(usage, '$.outputTokens') IN ('integer', 'real')
      AND json_extract(usage, '$.outputTokens') >= 0
      THEN json_extract(usage, '$.outputTokens') ELSE 0 END
  END AS INTEGER) AS tokens,
        CAST(CASE WHEN json_type(usage, '$.cacheReadInputTokens') IN ('integer', 'real')
      AND json_extract(usage, '$.cacheReadInputTokens') >= 0
      THEN json_extract(usage, '$.cacheReadInputTokens') ELSE 0 END AS INTEGER) AS cache_tokens
      FROM claude_model_usage_entries
    ),
    claude_model_token_rows AS (
      SELECT activity_id, thread_id, turn_id, created_at, dispatch_origin, model, tokens,
        MIN(tokens, cache_tokens) AS cache_tokens
      FROM claude_model_token_candidates
      WHERE tokens > 0
    ),
    -- cache_tokens is the part of tokens read from the prompt cache. A main
    -- loop without an exact result split retains only observed cache reads;
    -- output tokens must never inherit the prompt's cache ratio.
    claude_token_rows AS (
      SELECT thread_id, turn_id, created_at, dispatch_origin, model, tokens, cache_tokens
      FROM claude_model_token_rows
      UNION ALL
      SELECT c.thread_id, c.turn_id, c.created_at, c.dispatch_origin, c.model,
        CAST(c.main_tokens AS INTEGER) AS tokens,
        CAST(MIN(c.main_tokens, COALESCE(
          c.main_cache_read_tokens,
          c.request_cache_read_tokens,
          0
        )) AS INTEGER) AS cache_tokens
      FROM claude_completed c
      WHERE c.main_tokens > 0
        AND NOT EXISTS (
          SELECT 1 FROM claude_model_token_rows m WHERE m.activity_id = c.activity_id
        )
    )
  ,
    token_activity AS (
      SELECT
        a.thread_id AS thread_id,
        COALESCE(
          tm.provider,
          CASE
            WHEN tm.instanceId = s.provider_instance_id THEN s.provider_name
            ELSE tm.instanceId
          END,
          json_extract(a.payload_json, '$.provider'),
          CASE
            WHEN th.model_selection_json IS NOT NULL AND json_valid(th.model_selection_json)
            THEN json_extract(th.model_selection_json, '$.provider')
          END,
          CASE
            WHEN th.model_selection_json IS NOT NULL AND json_valid(th.model_selection_json)
            THEN CASE
              WHEN json_extract(th.model_selection_json, '$.instanceId') = s.provider_instance_id
              THEN s.provider_name
              ELSE json_extract(th.model_selection_json, '$.instanceId')
            END
          END,
          s.provider_name,
          'unknown'
        ) AS provider,
        COALESCE(
          tm.instanceId,
          CASE
            WHEN th.model_selection_json IS NOT NULL AND json_valid(th.model_selection_json)
            THEN json_extract(th.model_selection_json, '$.instanceId')
          END,
          s.provider_instance_id,
          tm.provider,
          CASE
            WHEN th.model_selection_json IS NOT NULL AND json_valid(th.model_selection_json)
            THEN json_extract(th.model_selection_json, '$.provider')
          END,
          s.provider_name,
          'unknown'
        ) AS instanceId,
        COALESCE(
          json_extract(a.payload_json, '$.provider'),
          tm.provider,
          CASE
            WHEN th.model_selection_json IS NOT NULL AND json_valid(th.model_selection_json)
            THEN json_extract(th.model_selection_json, '$.provider')
          END,
          'unknown'
        ) AS counter_provider,
        COALESCE(
          tm.model,
          CASE
            WHEN th.model_selection_json IS NOT NULL
              AND json_valid(th.model_selection_json)
              AND (
                json_extract(a.payload_json, '$.provider') IS NULL
                OR json_extract(a.payload_json, '$.provider') =
                  json_extract(th.model_selection_json, '$.provider')
              )
            THEN json_extract(th.model_selection_json, '$.model')
          END,
          'unknown'
        ) AS model,
        CASE
          -- Codex restores lifetime counters on native-thread resume. Older
          -- projection rows stamped a runtime generation after its UUID;
          -- that process identity must not start a second lifetime baseline.
          WHEN json_extract(a.payload_json, '$.provider') = 'codex'
            AND INSTR(json_extract(a.payload_json, '$.usageSessionId'), ':') > 0
          THEN SUBSTR(json_extract(a.payload_json, '$.usageSessionId'), 1,
            INSTR(json_extract(a.payload_json, '$.usageSessionId'), ':') - 1)
          ELSE COALESCE(CAST(json_extract(a.payload_json, '$.usageSessionId') AS TEXT), '')
        END AS usageSessionId,
        CAST(json_extract(a.payload_json, '$.totalProcessedTokens') AS INTEGER) AS tp,
        CAST(json_extract(a.payload_json, '$.usedTokens') AS INTEGER) AS ut,
        -- The session's cached input, on the same scale as totalProcessedTokens.
        CAST(json_extract(a.payload_json, '$.cumulativeUsage.cachedInputTokens') AS INTEGER) AS ct,
        pm.dispatch_origin AS dispatch_origin,
        a.sequence AS sequence,
        a.created_at AS created_at,
        a.activity_id AS activity_id
      FROM projection_thread_activities a
      JOIN projection_threads th ON th.thread_id = a.thread_id
      LEFT JOIN projection_thread_sessions s ON s.thread_id = th.thread_id
      LEFT JOIN turn_model tm
        ON tm.thread_id = a.thread_id
       AND tm.turn_id = a.turn_id
      LEFT JOIN projection_turns pt
        ON pt.thread_id = a.thread_id
       AND pt.turn_id = a.turn_id
      LEFT JOIN projection_thread_messages pm
        ON pm.thread_id = pt.thread_id
       AND pm.message_id = pt.pending_message_id
      WHERE a.kind = 'context-window.updated'

        AND COALESCE(
          json_extract(a.payload_json, '$.totalProcessedTokens'),
          json_extract(a.payload_json, '$.usedTokens')
        ) IS NOT NULL
    ),
    -- Claude's verified per-turn results are counted separately below. Drop
    -- provisional/legacy Claude context rows before windowing so they cannot
    -- change a neighboring provider's cumulative or used-only delta.
    ev AS (
      SELECT * FROM token_activity WHERE provider != 'claudeAgent'
    ),
    provider_model_scale AS (
      SELECT thread_id, provider, instanceId, model, usageSessionId,
        MAX(tp IS NOT NULL) AS has_cumulative
      FROM ev
      GROUP BY thread_id, provider, instanceId, model, usageSessionId
    ),
    cumulative_kept AS (
      SELECT
        thread_id,
        counter_provider,
        provider,
        instanceId,
        model,
        usageSessionId,
        tp AS tot,
        ct AS cached_tot,
        dispatch_origin,
        sequence,
        created_at,
        activity_id
      FROM ev
      WHERE tp IS NOT NULL
    ),
    cumulative_delta AS (
      SELECT
        thread_id,
        created_at,
        provider,
        instanceId,
        model,
        dispatch_origin,
        d,
        -- A cache counter with no baseline in this series attributes nothing.
        MIN(d, CASE
          WHEN cached_tot IS NULL THEN 0
          WHEN previous_tot IS NULL OR tot < previous_tot THEN cached_tot
          WHEN previous_cached_tot IS NULL THEN 0
          ELSE MAX(0, cached_tot - previous_cached_tot)
        END) AS cache_d
      FROM (
        SELECT
          thread_id,
          created_at,
          provider,
          instanceId,
          model,
          dispatch_origin,
          tot,
          previous_tot,
          cached_tot,
          previous_cached_tot,
          CASE
            WHEN previous_tot IS NULL OR tot < previous_tot THEN tot
            ELSE MAX(0, tot - previous_tot)
          END AS d
        FROM (
          SELECT
            thread_id,
            counter_provider,
            created_at,
            provider,
            instanceId,
            model,
            usageSessionId,
            dispatch_origin,
            tot,
            cached_tot,
            LAG(tot) OVER (
              PARTITION BY thread_id, counter_provider, usageSessionId
    ORDER BY
      CASE WHEN sequence IS NULL THEN 0 ELSE 1 END ASC,
      sequence ASC,
      created_at ASC,
      activity_id ASC

            ) AS previous_tot,
            LAG(cached_tot) OVER (
              PARTITION BY thread_id, counter_provider, usageSessionId
    ORDER BY
      CASE WHEN sequence IS NULL THEN 0 ELSE 1 END ASC,
      sequence ASC,
      created_at ASC,
      activity_id ASC

            ) AS previous_cached_tot
          FROM cumulative_kept
        )
      )
    ),
    used_only_kept AS (
      SELECT
        ev.thread_id AS thread_id,
        ev.counter_provider AS counter_provider,
        ev.provider AS provider,
        ev.instanceId AS instanceId,
        ev.model AS model,
        ev.usageSessionId AS usageSessionId,
        ev.ut AS tot,
        ev.dispatch_origin AS dispatch_origin,
        ev.sequence AS sequence,
        ev.created_at AS created_at,
        ev.activity_id AS activity_id
      FROM ev
      JOIN provider_model_scale pms
        ON pms.thread_id = ev.thread_id
       AND pms.provider = ev.provider
       AND pms.instanceId = ev.instanceId
       AND pms.model = ev.model
       AND pms.usageSessionId = ev.usageSessionId
      WHERE ev.tp IS NULL
        AND ev.ut IS NOT NULL
        AND NOT pms.has_cumulative
    ),
    used_only_delta AS (
      SELECT
        thread_id,
        created_at,
        provider,
        instanceId,
        model,
        usageSessionId,
        dispatch_origin,
        CASE
          WHEN previous_tot IS NULL THEN tot
          WHEN tot < previous_tot
            AND (
              provider != previous_provider
              OR instanceId != previous_instance_id
              OR model != previous_model
            )
          THEN tot
          ELSE MAX(0, tot - previous_tot)
        END AS d
      FROM (
        SELECT
          thread_id,
          counter_provider,
          created_at,
          provider,
          instanceId,
          model,
          usageSessionId,
          dispatch_origin,
          tot,
          LAG(tot) OVER (
            PARTITION BY thread_id, counter_provider, usageSessionId
    ORDER BY
      CASE WHEN sequence IS NULL THEN 0 ELSE 1 END ASC,
      sequence ASC,
      created_at ASC,
      activity_id ASC

          ) AS previous_tot,
          LAG(provider) OVER (
            PARTITION BY thread_id, counter_provider, usageSessionId
    ORDER BY
      CASE WHEN sequence IS NULL THEN 0 ELSE 1 END ASC,
      sequence ASC,
      created_at ASC,
      activity_id ASC

          )
            AS previous_provider,
          LAG(instanceId) OVER (
            PARTITION BY thread_id, counter_provider, usageSessionId
    ORDER BY
      CASE WHEN sequence IS NULL THEN 0 ELSE 1 END ASC,
      sequence ASC,
      created_at ASC,
      activity_id ASC

          )
            AS previous_instance_id,
          LAG(model) OVER (
            PARTITION BY thread_id, counter_provider, usageSessionId
    ORDER BY
      CASE WHEN sequence IS NULL THEN 0 ELSE 1 END ASC,
      sequence ASC,
      created_at ASC,
      activity_id ASC

          )
            AS previous_model
        FROM used_only_kept
      )
    ),
    token_delta_rows AS (
      SELECT thread_id, created_at, provider, instanceId, model, dispatch_origin, d AS tokens,
        cache_d AS cache_tokens
      FROM cumulative_delta
      UNION ALL
      SELECT thread_id, created_at, provider, instanceId, model, dispatch_origin, d AS tokens,
        0 AS cache_tokens
      FROM used_only_delta
      UNION ALL
      SELECT
        c.thread_id,
        c.created_at,
        'claudeAgent',
        COALESCE(tm.instanceId, s.provider_instance_id, 'claudeAgent'),
        c.model,
        c.dispatch_origin,
        c.tokens,
        c.cache_tokens
      FROM claude_token_rows c
      LEFT JOIN turn_model tm
        ON tm.thread_id = c.thread_id
       AND tm.turn_id = c.turn_id
      LEFT JOIN projection_thread_sessions s ON s.thread_id = c.thread_id
    )
   SELECT r.created_at,r.provider,r.instanceId,r.model,r.dispatch_origin,r.tokens,r.cache_tokens,t.project_id
FROM token_delta_rows r LEFT JOIN projection_threads t ON t.thread_id=r.thread_id
WHERE r.tokens>0 AND (?1 IS NULL OR (t.thread_id IS NOT NULL AND r.created_at>=?1 AND r.created_at<?2))
UNION ALL
SELECT d.created_at,COALESCE(d.provider,'unknown'),COALESCE(d.provider_instance_id,d.provider,'unknown'),
       COALESCE(d.model,'unknown'),'user',d.tokens,0,dt.project_id
FROM profile_stats_deleted_tokens d LEFT JOIN profile_stats_deleted_threads dt ON dt.thread_id=d.thread_id
WHERE d.tokens>0 AND (COALESCE(d.provider,'unknown')!='claudeAgent' OR d.token_accounting_version=1)
AND (?1 IS NULL OR (d.created_at>=?1 AND d.created_at<?2))
