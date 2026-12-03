/**
 * Additive partial indexes eliminating full-table scans on `projection_turns`
 * (latest-turn lookup and turn-history updatedAt max) and `provider_runtime_events`
 * (checkpoint-relevant retention and replay scans).
 */
import * as Effect from "effect/Effect";
import * as SqlClient from "effect/unstable/sql/SqlClient";

import { tableExists } from "./schemaHelpers.ts";

export default Effect.gen(function* () {
  const sql = yield* SqlClient.SqlClient;

  if (yield* tableExists(sql, "projection_turns")) {
    yield* sql`
      CREATE INDEX IF NOT EXISTS idx_projection_turns_thread_latest
      ON projection_turns(thread_id, requested_at DESC, turn_id DESC)
      WHERE turn_id IS NOT NULL
    `;
    yield* sql`
      CREATE INDEX IF NOT EXISTS idx_projection_turns_requested_at
      ON projection_turns(requested_at)
      WHERE turn_id IS NOT NULL
    `;
    yield* sql`
      CREATE INDEX IF NOT EXISTS idx_projection_turns_started_at
      ON projection_turns(started_at)
      WHERE turn_id IS NOT NULL AND started_at IS NOT NULL
    `;
    yield* sql`
      CREATE INDEX IF NOT EXISTS idx_projection_turns_completed_at
      ON projection_turns(completed_at)
      WHERE turn_id IS NOT NULL AND completed_at IS NOT NULL
    `;
  }

  if (yield* tableExists(sql, "provider_runtime_events")) {
    yield* sql`
      CREATE INDEX IF NOT EXISTS idx_provider_runtime_events_checkpoint_relevant
      ON provider_runtime_events(thread_id, event_type, sequence)
      WHERE event_type IN ('turn.started', 'turn.completed', 'item.completed')
    `;
  }
});
