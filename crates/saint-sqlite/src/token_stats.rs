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
        let mut q = self
            .connection()
            .prepare(include_str!("token_deltas.sql"))?;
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
