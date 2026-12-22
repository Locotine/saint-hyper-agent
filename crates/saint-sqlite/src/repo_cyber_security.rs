//! Cyber Security assessments: one row per run, its findings and its scanners' state.

use rusqlite::{params, OptionalExtension, Row};
use serde_json::{json, Map, Value};

use crate::repo::now_iso;
use crate::{SqliteStore, SqliteStoreError};

pub struct NewAssessment<'a> {
    pub id: &'a str,
    pub project_id: &'a str,
    pub flow_id: Option<&'a str>,
    pub threshold: &'a str,
    pub inventory: &'a Value,
    pub categories: &'a [&'a str],
    /// The steps a partial run was limited to.
    pub steps: Option<&'a [String]>,
    /// The scanners that will run; each starts as `pending`.
    pub scanners: &'a [&'a str],
}

pub struct NewFinding<'a> {
    /// Deterministic, so two windows settling the same run write the same rows.
    pub id: String,
    pub title: &'a str,
    pub severity: &'a str,
    pub category: &'a str,
    pub file: Option<&'a str>,
    pub line: Option<i64>,
    pub detail: &'a str,
    pub fix: &'a str,
}

/// One scanner's state in an assessment.
pub struct ScannerRun {
    pub id: String,
    pub status: String,
    pub summary: String,
    pub findings: i64,
    pub attention: Option<String>,
}

fn parsed(text: &str, fallback: Value) -> Value {
    serde_json::from_str(text).unwrap_or(fallback)
}

const FINDING_COLUMNS: &str = "finding_id, project_id, assessment_id, title, severity, category, \
     file, line, detail, fix, status, source, fix_thread_id, created_at, updated_at";

fn finding(row: &Row) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": row.get::<_, String>(0)?,
        "projectId": row.get::<_, String>(1)?,
        "assessmentId": row.get::<_, String>(2)?,
        "title": row.get::<_, String>(3)?,
        "severity": row.get::<_, String>(4)?,
        "category": row.get::<_, String>(5)?,
        "file": row.get::<_, Option<String>>(6)?,
        "line": row.get::<_, Option<i64>>(7)?,
        "detail": row.get::<_, String>(8)?,
        "fix": row.get::<_, String>(9)?,
        "status": row.get::<_, String>(10)?,
        "source": row.get::<_, String>(11)?,
        "fixThreadId": row.get::<_, Option<String>>(12)?,
        "createdAt": row.get::<_, String>(13)?,
        "updatedAt": row.get::<_, String>(14)?,
    }))
}

impl SqliteStore {
    pub fn latest_cyber_assessment(
        &self,
        project_id: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
        self.cyber_assessment_where(
            "project_id = ?1 ORDER BY started_at DESC LIMIT 1",
            project_id,
        )
    }

    pub fn cyber_assessment(&self, id: &str) -> Result<Option<Value>, SqliteStoreError> {
        self.cyber_assessment_where("assessment_id = ?1", id)
    }

    fn cyber_assessment_where(
        &self,
        condition: &str,
        value: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
        let sql = format!(
            "SELECT assessment_id, project_id, flow_id, verdict, threshold, inventory_json,
                    categories_json, steps_json, error, started_at, finished_at
             FROM cyber_security_assessments WHERE {condition}"
        );
        let found = self
            .conn
            .query_row(&sql, params![value], |row| {
                let inventory = parsed(&row.get::<_, String>(5)?, Value::Null);
                let list = |key: &str| match &inventory[key] {
                    Value::Array(items) => json!(items),
                    _ => json!([]),
                };
                let steps: Option<String> = row.get(7)?;
                Ok(json!({
                    "id": row.get::<_, String>(0)?,
                    "projectId": row.get::<_, String>(1)?,
                    "flowId": row.get::<_, Option<String>>(2)?,
                    "verdict": row.get::<_, String>(3)?,
                    "threshold": row.get::<_, String>(4)?,
                    "inventory": {
                        "languages": list("languages"),
                        "frameworks": list("frameworks"),
                        "surfaces": list("surfaces"),
                        "manifests": list("manifests"),
                    },
                    "categories": parsed(&row.get::<_, String>(6)?, json!([])),
                    "steps": steps.map_or(Value::Null, |steps| parsed(&steps, Value::Null)),
                    "counts": Value::Null,
                    "error": row.get::<_, Option<String>>(8)?,
                    "startedAt": row.get::<_, String>(9)?,
                    "finishedAt": row.get::<_, Option<String>>(10)?,
                }))
            })
            .optional()?;
        let Some(mut assessment) = found else {
            return Ok(None);
        };
        let mut counts: Map<String, Value> = ["critical", "high", "medium", "low"]
            .into_iter()
            .map(|severity| (severity.to_string(), json!(0)))
            .collect();
        let mut rows = self.conn.prepare(
            "SELECT severity, COUNT(*) FROM cyber_security_findings
             WHERE assessment_id = ?1 AND status != 'resolved' GROUP BY severity",
        )?;
        let rows = rows.query_map(params![assessment["id"].as_str()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (severity, count) = row?;
            if let Some(slot) = counts.get_mut(&severity) {
                *slot = json!(count);
            }
        }
        assessment["counts"] = Value::Object(counts);
        Ok(Some(assessment))
    }

    pub fn cyber_findings(&self, assessment_id: &str) -> Result<Vec<Value>, SqliteStoreError> {
        let mut rows = self.conn.prepare(&format!(
            "SELECT {FINDING_COLUMNS} FROM cyber_security_findings
             WHERE assessment_id = ?1 ORDER BY created_at ASC, rowid ASC"
        ))?;
        let found = rows
            .query_map(params![assessment_id], finding)?
            .collect::<Result<_, _>>()?;
        Ok(found)
    }

    /// Records a run together with its scanners, so nobody can read it as having none. A run
    /// with nothing to do has already passed.
    pub fn insert_cyber_assessment(&self, new: &NewAssessment) -> Result<(), SqliteStoreError> {
        let now = now_iso();
        let has_work = new.flow_id.is_some() || !new.scanners.is_empty();
        let transaction = self.conn.unchecked_transaction()?;
        transaction.execute(
            "INSERT INTO cyber_security_assessments (assessment_id, project_id, flow_id, verdict,
                 threshold, inventory_json, categories_json, steps_json, started_at, finished_at,
                 ingested)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                new.id,
                new.project_id,
                new.flow_id,
                if has_work { "running" } else { "pass" },
                new.threshold,
                new.inventory.to_string(),
                json!(new.categories).to_string(),
                new.steps.map(|steps| json!(steps).to_string()),
                now,
                (!has_work).then_some(&now),
                !has_work,
            ],
        )?;
        for scanner in new.scanners {
            transaction.execute(
                "INSERT INTO cyber_security_scanner_runs (assessment_id, scanner_id, status, started_at)
                 VALUES (?1, ?2, 'pending', ?3)",
                params![new.id, scanner, now],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// `source` is `review` or `scanner:<id>`. Findings already stored are left as they are.
    pub fn insert_cyber_findings(
        &self,
        project_id: &str,
        assessment_id: &str,
        source: &str,
        findings: &[NewFinding],
    ) -> Result<(), SqliteStoreError> {
        let now = now_iso();
        let transaction = self.conn.unchecked_transaction()?;
        for new in findings {
            transaction.execute(
                "INSERT INTO cyber_security_findings (finding_id, project_id, assessment_id, title,
                     severity, category, file, line, detail, fix, status, source, created_at,
                     updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'open', ?11, ?12, ?12)
                 ON CONFLICT (finding_id) DO NOTHING",
                params![
                    new.id,
                    project_id,
                    assessment_id,
                    new.title,
                    new.severity,
                    new.category,
                    new.file,
                    new.line,
                    new.detail,
                    new.fix,
                    source,
                    now
                ],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn cyber_scanner_runs(
        &self,
        assessment_id: &str,
    ) -> Result<Vec<ScannerRun>, SqliteStoreError> {
        let mut rows = self.conn.prepare(
            "SELECT scanner_id, status, summary, finding_count, attention
             FROM cyber_security_scanner_runs WHERE assessment_id = ?1 ORDER BY scanner_id ASC",
        )?;
        let runs = rows
            .query_map(params![assessment_id], |row| {
                Ok(ScannerRun {
                    id: row.get(0)?,
                    status: row.get(1)?,
                    summary: row.get(2)?,
                    findings: row.get(3)?,
                    attention: row.get(4)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(runs)
    }

    pub fn save_cyber_scanner_run(
        &self,
        assessment_id: &str,
        run: &ScannerRun,
    ) -> Result<(), SqliteStoreError> {
        let finished = !matches!(run.status.as_str(), "pending" | "running");
        self.conn.execute(
            "UPDATE cyber_security_scanner_runs
             SET status = ?3, summary = ?4, finding_count = ?5, attention = ?6, finished_at = ?7
             WHERE assessment_id = ?1 AND scanner_id = ?2",
            params![
                assessment_id,
                run.id,
                run.status,
                run.summary,
                run.findings,
                run.attention,
                finished.then(now_iso)
            ],
        )?;
        Ok(())
    }

    /// Scanners a server restart cut off can never finish: mark them so the verdict can.
    pub fn fail_interrupted_cyber_scanners(
        &self,
        assessment_id: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE cyber_security_scanner_runs
             SET status = 'failed', summary = 'Interrupted by a server restart.', finished_at = ?2
             WHERE assessment_id = ?1 AND status IN ('pending', 'running')",
            params![assessment_id, now_iso()],
        )?;
        Ok(())
    }

    /// Closes a run once; a second call changes nothing.
    pub fn finish_cyber_assessment(
        &self,
        assessment_id: &str,
        verdict: &str,
        error: Option<&str>,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE cyber_security_assessments
             SET verdict = ?2, error = ?3, finished_at = ?4, ingested = 1
             WHERE assessment_id = ?1 AND ingested = 0",
            params![assessment_id, verdict, error, now_iso()],
        )?;
        Ok(())
    }

    /// Changes the verdict of a run that already passed or failed.
    pub fn set_cyber_verdict(
        &self,
        assessment_id: &str,
        verdict: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE cyber_security_assessments SET verdict = ?2
             WHERE assessment_id = ?1 AND verdict IN ('pass', 'fail')",
            params![assessment_id, verdict],
        )?;
        Ok(())
    }

    /// `None` when the project has no such finding.
    pub fn set_cyber_finding_status(
        &self,
        project_id: &str,
        finding_id: &str,
        status: &str,
        fix_thread_id: Option<&str>,
    ) -> Result<Option<Value>, SqliteStoreError> {
        let found = self
            .conn
            .query_row(
                &format!(
                    "UPDATE cyber_security_findings
                     SET status = ?3, fix_thread_id = COALESCE(?4, fix_thread_id), updated_at = ?5
                     WHERE finding_id = ?2 AND project_id = ?1
                     RETURNING {FINDING_COLUMNS}"
                ),
                params![project_id, finding_id, status, fix_thread_id, now_iso()],
                finding,
            )
            .optional()?;
        Ok(found)
    }
}
