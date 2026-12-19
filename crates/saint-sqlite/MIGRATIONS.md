# SQLite upgrades

The retired TypeScript server recorded migrations 1 through 145 in
`effect_sql_migrations`. The reference is commit `5061638e78` under
`apps/server/src/persistence/Migrations`.

- `legacy.sql` freezes the SQL executed by that lineage. Each `-- migration`
  header starts a version. Each `-- add` line is a guarded column addition
  interpreted by `legacy.rs`. Running this file directly as SQL skips those
  steps. Versions 35, 121 and 122 also require Rust row conversions.
- `SqliteStore::run_migrations` checks the recorded prefix, repairs known names
  at 32 and 54, runs missing steps, installs `schema.sql`, and commits together.
  A gap, an unknown name outside the supported repairs, or a newer version
  aborts startup. Preserve the original database and tracker for diagnosis.
- Fresh databases and native stores with no recorded TypeScript history use the
  canonical schema and native repairs. Do not infer a historical version from
  the number of tables or insert guessed tracker entries.
- Migration 122 interrupts active runs with legacy permission snapshots that
  cannot prove their provider account. Review the automation account before
  scheduling a replacement run.

Keep the compatibility history frozen. For new native changes, update the
canonical schema, implement the upgrade for existing stores, and test both
fresh creation and repeated upgrades. Run `bun run migrations:check` and
`cargo test -p saint-sqlite`. Use disposable copies for historical comparisons
and check both `PRAGMA integrity_check` and `PRAGMA foreign_key_check`.
