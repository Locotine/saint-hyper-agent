use crate::{SqliteStore, SqliteStoreError};

pub struct TokenDelta {
    pub created_at: String,
    pub provider: String,
    pub instance: String,
    pub model: String,
    pub origin: Option<String>,
    pub tokens: u64,
    pub cache: u64,
    pub project: Option<String>,
}
impl SqliteStore {
    pub fn token_deltas(
        &self,
        range: Option<(&str, &str)>,
    ) -> Result<Vec<TokenDelta>, SqliteStoreError> {
        let mut q = self.connection().prepare(concat!(
            include_str!("token_delta_ctes.sql"),
            include_str!("token_deltas.sql")
        ))?;
        let rows = q.query_map([range.map(|r| r.0), range.map(|r| r.1)], |r| {
            let tokens = r.get::<_, f64>(5)?.round() as u64;
            Ok(TokenDelta {
                created_at: r.get(0)?,
                provider: r
                    .get::<_, Option<String>>(1)?
                    .unwrap_or_else(|| "unknown".into()),
                instance: r
                    .get::<_, Option<String>>(2)?
                    .unwrap_or_else(|| "unknown".into()),
                model: r
                    .get::<_, Option<String>>(3)?
                    .unwrap_or_else(|| "unknown".into()),
                origin: r.get(4)?,
                tokens,
                cache: (r.get::<_, Option<f64>>(6)?.unwrap_or_default().round() as u64).min(tokens),
                project: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}
/// One row of a purged thread's token snapshot (`profile_stats_deleted_tokens`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadTokenSnapshotRow {
    pub created_at: String,
    pub provider: Option<String>,
    pub instance_id: Option<String>,
    pub model: Option<String>,
    pub tokens: i64,
}

/// The user-dispatched token deltas of one thread, as the live profile counts them,
/// summed per timestamp and provider, instance and model (TypeScript
/// `aggregateThreadTokenRows` plus its Claude rows). Deltas need the thread's whole ordered
/// history, so they are computed before the thread filter. Runs on a connection or an open
/// transaction.
pub fn thread_token_snapshot_on(
    conn: &rusqlite::Connection,
    thread_id: &str,
) -> rusqlite::Result<Vec<ThreadTokenSnapshotRow>> {
    let sql = concat!(
        include_str!("token_delta_ctes.sql"),
        "SELECT created_at, provider, instanceId, model, SUM(tokens)
             FROM token_delta_rows
             WHERE thread_id = ?1 AND tokens > 0
               AND (dispatch_origin IS NULL OR dispatch_origin = 'user')
             GROUP BY created_at, provider, instanceId, model
             ORDER BY created_at, provider, instanceId, model"
    );
    let mut q = conn.prepare(sql)?;
    let rows = q.query_map([thread_id], |r| {
        Ok(ThreadTokenSnapshotRow {
            created_at: r.get(0)?,
            provider: r.get(1)?,
            instance_id: r.get(2)?,
            model: r.get(3)?,
            tokens: r.get::<_, f64>(4)?.round() as i64,
        })
    })?;
    rows.collect()
}

#[test]
fn deleted_token_history_excludes_uncorrected_claude_rows() {
    let db = SqliteStore::open_in_memory().unwrap();
    db.run_migrations().unwrap();
    db.connection().execute_batch("INSERT INTO profile_stats_deleted_tokens(thread_id,created_at,provider,model,tokens,token_accounting_version) VALUES ('t','2026-01-02','codex','sample',40,0),('x','2026-01-02','claudeAgent','other',99,0)").unwrap();
    let rows = db.token_deltas(None).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].tokens, 40);
    assert!(db
        .token_deltas(Some(("2026-01-01", "2026-01-02")))
        .unwrap()
        .is_empty());
}
