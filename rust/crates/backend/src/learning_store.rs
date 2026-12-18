// SPDX-License-Identifier: GPL-3.0-only
//! Compatible SQLite queue. Call on the owned blocking application lane;
//! network classification occurs outside its lock and outside transactions.
pub use crate::dictionary::{DictionarySyncDelta, apply_dictionary_sync_deltas};
use crate::{
    dictionary::{
        Dictionary, DictionaryEdit, Entry, InvalidDictionaryEdit, Mutation, UndoIdentity,
    },
    learning::{self, Decision, LEARNING_MODEL, LEARNING_PROMPT_VERSION},
    sync::crdt::{DictionaryCrdt, HlcClock},
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::Path,
    time::Duration,
};
use uuid::Uuid;

type ReviewMetadata = std::collections::HashMap<String, (u64, Option<String>)>;

const ACTIVE_STATUSES: &str = "('review','pending','processing','retry','applying','reverting')";
const MAX_ACTIVE_JOBS: usize = 1_000;
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(3600);
const DISPLAY_COLUMNS: &str = "id,status,created_at,updated_at,error,result_json,observation_id,
    candidate_index,candidate_count,model,prompt_version,apply_origin,app_name";
const PROCESSING_LEASE_SECONDS: f64 = 120.0;

#[derive(Deserialize, Serialize)]
enum StagedMutation {
    Apply {
        edit: DictionaryEdit,
        previous: Option<Decision>,
    },
    Rename(DictionaryEdit),
}

const REDACTED: &str =
    r#"{"raw_text":"","pasted_text":"","original_text":"","baseline_text":"","edited_text":""}"#;

#[derive(Clone, Debug, Serialize)]
pub struct Job {
    pub id: String,
    pub evidence: Value,
    pub status: String,
    pub created_at: f64,
    pub updated_at: f64,
    pub attempt_count: u32,
    pub next_retry_at: f64,
    pub error: String,
    pub result: Option<Decision>,
    pub term_created: bool,
    pub aliases_added: Vec<String>,
    pub observation_id: String,
    pub candidate_index: u32,
    pub candidate_count: u32,
    pub notification_emitted: bool,
    pub model: String,
    pub prompt_version: u32,
    pub apply_origin: String,
    pub app_name: String,
}
fn row(r: &Row<'_>) -> rusqlite::Result<Job> {
    read_job(r, true)
}

fn read_job(r: &Row<'_>, full: bool) -> rusqlite::Result<Job> {
    let json_error =
        |e| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e));
    let decision: Option<String> = r.get("result_json")?;
    Ok(Job {
        id: r.get("id")?,
        evidence: if full {
            serde_json::from_str(r.get_ref("evidence_json")?.as_str()?).map_err(json_error)?
        } else {
            Value::Null
        },
        status: r.get("status")?,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
        attempt_count: if full { r.get("attempt_count")? } else { 0 },
        next_retry_at: if full { r.get("next_retry_at")? } else { 0.0 },
        error: r.get("error")?,
        result: decision
            .map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(json_error)?,
        term_created: if full { r.get("term_created")? } else { false },
        aliases_added: if full {
            serde_json::from_str(r.get_ref("aliases_added_json")?.as_str()?).map_err(json_error)?
        } else {
            Vec::new()
        },
        observation_id: r.get("observation_id")?,
        candidate_index: r.get("candidate_index")?,
        candidate_count: r.get("candidate_count")?,
        notification_emitted: if full {
            r.get("notification_emitted")?
        } else {
            false
        },
        model: r.get("model")?,
        prompt_version: r.get("prompt_version")?,
        apply_origin: r.get("apply_origin")?,
        app_name: r.get("app_name")?,
    })
}

fn mapping_signature(decision: &Decision) -> (String, BTreeSet<String>) {
    (
        learning::fold(decision.term.trim()),
        decision
            .aliases
            .iter()
            .map(|alias| learning::fold(alias.trim()))
            .filter(|alias| !alias.is_empty())
            .collect(),
    )
}

fn same_mapping(a: &Decision, b: &Decision) -> bool {
    let (ta, aa) = mapping_signature(a);
    let (tb, ab) = mapping_signature(b);
    !ta.is_empty() && ta == tb && !aa.is_empty() && aa == ab
}

fn mapping_covered_by(candidate: &Decision, resolved: &Decision) -> bool {
    let (tc, ac) = mapping_signature(candidate);
    let (tr, ar) = mapping_signature(resolved);
    if tc.is_empty() || tc != tr {
        return false;
    }
    if ac.is_empty() {
        return true;
    }
    ac.is_subset(&ar)
}

pub struct LearningStore {
    connection: Connection,
    next_prune_at: std::cell::Cell<f64>,
}
impl LearningStore {
    pub fn open(path: &Path, now: f64) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        connection.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;
            CREATE TABLE IF NOT EXISTS dictionary_learning_jobs (
                id TEXT PRIMARY KEY,evidence_json TEXT NOT NULL,status TEXT NOT NULL,created_at REAL NOT NULL,updated_at REAL NOT NULL,
                attempt_count INTEGER NOT NULL DEFAULT 0,next_retry_at REAL NOT NULL DEFAULT 0,error TEXT NOT NULL DEFAULT '',
                result_json TEXT,term_created INTEGER NOT NULL DEFAULT 0,aliases_added_json TEXT NOT NULL DEFAULT '[]',
                observation_id TEXT NOT NULL DEFAULT '',candidate_index INTEGER NOT NULL DEFAULT 0,candidate_count INTEGER NOT NULL DEFAULT 1,
                notification_emitted INTEGER NOT NULL DEFAULT 0,model TEXT NOT NULL DEFAULT 'deepseek-v4.1-flash-1017',prompt_version INTEGER NOT NULL DEFAULT 5,
                apply_origin TEXT NOT NULL DEFAULT 'automatic',app_name TEXT NOT NULL DEFAULT '');
            CREATE TABLE IF NOT EXISTS dictionary_learning_confirmations (alias TEXT NOT NULL,term TEXT NOT NULL,source_id TEXT NOT NULL,created_at REAL NOT NULL,PRIMARY KEY(alias,term,source_id));
            CREATE TABLE IF NOT EXISTS dictionary_learning_suppressed (alias TEXT NOT NULL,term TEXT NOT NULL,PRIMARY KEY(alias,term));",
        )?;
        let columns = connection
            .prepare_cached("PRAGMA table_info(dictionary_learning_jobs)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (name, definition) in [
            ("model", "TEXT NOT NULL DEFAULT 'qwen3.7-plus'"),
            ("prompt_version", "INTEGER NOT NULL DEFAULT 1"),
            ("observation_id", "TEXT NOT NULL DEFAULT ''"),
            ("candidate_index", "INTEGER NOT NULL DEFAULT 0"),
            ("candidate_count", "INTEGER NOT NULL DEFAULT 1"),
            ("notification_emitted", "INTEGER NOT NULL DEFAULT 0"),
            ("apply_origin", "TEXT NOT NULL DEFAULT 'automatic'"),
            ("app_name", "TEXT NOT NULL DEFAULT ''"),
        ] {
            if !columns.iter().any(|c| c == name) {
                connection.execute(
                    &format!("ALTER TABLE dictionary_learning_jobs ADD COLUMN {name} {definition}"),
                    [],
                )?;
            }
        }
        connection.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_dictionary_learning_due ON dictionary_learning_jobs(status,next_retry_at,created_at);
            CREATE INDEX IF NOT EXISTS idx_dictionary_learning_observation ON dictionary_learning_jobs(observation_id,candidate_index);
            CREATE INDEX IF NOT EXISTS idx_learning_created ON dictionary_learning_jobs(created_at DESC, id DESC);
            CREATE INDEX IF NOT EXISTS idx_learning_confirmations_alias ON dictionary_learning_confirmations(alias, created_at DESC);
            CREATE TABLE IF NOT EXISTS dictionary_mutations (id TEXT PRIMARY KEY, staged_json TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS dictionary_learning_ownership (job_id TEXT PRIMARY KEY REFERENCES dictionary_learning_jobs(id) ON DELETE CASCADE, entry_id TEXT NOT NULL, undo_json TEXT NOT NULL);",
        )?;
        connection.execute(
            "UPDATE dictionary_learning_jobs SET status='retry',updated_at=?1,error='interrupted'
             WHERE status='applying' AND id NOT IN (SELECT id FROM dictionary_mutations)",
            [now],
        )?;
        let store = Self {
            connection,
            next_prune_at: std::cell::Cell::new(now),
        };
        store.prune_if_due(now)?;
        Ok(store)
    }
    pub(crate) fn prune_if_due(&self, now: f64) -> Result<()> {
        if now < self.next_prune_at.get() {
            return Ok(());
        }
        let tx = self.connection.unchecked_transaction()?;
        tx.prepare_cached(
            "DELETE FROM dictionary_learning_jobs WHERE id IN (
                SELECT id FROM (
                    SELECT id, row_number() OVER (
                        PARTITION BY status IN ('applied','ignored')
                        ORDER BY created_at DESC,id DESC
                    ) AS position
                    FROM dictionary_learning_jobs
                    WHERE status IN ('applied','ignored','reverted','failed')
                ) WHERE position > 500 LIMIT 1000
             ) AND (observation_id='' OR notification_emitted=1 OR NOT EXISTS (
                SELECT 1 FROM dictionary_learning_jobs sibling
                WHERE sibling.observation_id=dictionary_learning_jobs.observation_id
                AND sibling.status IN ('pending','processing','retry','applying','reverting')
             ))",
        )?
        .execute([])?;
        tx.prepare_cached("DELETE FROM dictionary_learning_confirmations WHERE rowid IN (SELECT rowid FROM dictionary_learning_confirmations WHERE created_at < ?1 LIMIT 1000)")?
            .execute([now - 180.0 * 86_400.0])?;
        tx.commit()?;
        self.connection.execute_batch("PRAGMA optimize;")?;
        self.next_prune_at
            .set(now + MAINTENANCE_INTERVAL.as_secs_f64());
        Ok(())
    }
    pub fn get(&self, id: &str) -> Result<Option<Job>> {
        Ok(self
            .connection
            .prepare_cached("SELECT * FROM dictionary_learning_jobs WHERE id=?1")?
            .query_row([id], row)
            .optional()?)
    }
    pub fn list(&self, limit: usize) -> Result<Vec<Job>> {
        Ok(self
            .connection
            .prepare_cached(
                "SELECT * FROM dictionary_learning_jobs ORDER BY created_at DESC,id DESC LIMIT ?1",
            )?
            .query_map([limit.clamp(1, 1000)], row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }
    pub fn list_for_ui(&self, history_limit: usize) -> Result<Vec<Job>> {
        let limit = history_limit.clamp(1, 1000);
        let mut jobs = self
            .connection
            .prepare_cached(
                "SELECT * FROM dictionary_learning_jobs \
                 WHERE status IN ('review','pending','processing','retry','applying','reverting') \
                 ORDER BY created_at DESC,id DESC",
            )?
            .query_map([], row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let recent = self
            .connection
            .prepare_cached(
                "SELECT * FROM dictionary_learning_jobs \
                 WHERE status NOT IN ('review','pending','processing','retry','applying','reverting') \
                 ORDER BY created_at DESC,id DESC LIMIT ?1",
            )?
            .query_map([limit], row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        jobs.extend(recent);
        jobs.sort_by(|a, b| {
            b.created_at
                .total_cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(jobs)
    }
    /// Legacy snapshots include active jobs and the latest terminal rows.
    /// Explicit pages use the same ordering and exclude unused evidence columns.
    pub(crate) fn list_display(&self, page: Option<(usize, usize)>) -> Result<Vec<Job>> {
        let sql = format!("SELECT {DISPLAY_COLUMNS} FROM (
             SELECT {DISPLAY_COLUMNS} FROM dictionary_learning_jobs WHERE status IN {ACTIVE_STATUSES}
             UNION ALL
             SELECT * FROM (
                 SELECT {DISPLAY_COLUMNS} FROM dictionary_learning_jobs WHERE status NOT IN {ACTIVE_STATUSES}
                 ORDER BY created_at DESC,id DESC LIMIT ?1
             )
        ) ORDER BY created_at DESC,id DESC LIMIT ?2 OFFSET ?3");
        let (history, limit, offset) = match page {
            Some((limit, offset)) => (-1_i64, limit.clamp(1, 100) as i64, i64::try_from(offset)?),
            None => (100, -1, 0),
        };
        Ok(self
            .connection
            .prepare_cached(&sql)?
            .query_map(params![history, limit, offset], |r| read_job(r, false))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn enqueue(&mut self, candidates: &[Value], now: f64) -> Result<Vec<Job>> {
        if candidates.is_empty() {
            return Ok(vec![]);
        }
        ensure!(candidates.len() <= 5, "too many correction candidates");
        let observation = learning::string(&candidates[0], "observation_id");
        ensure!(
            !observation.is_empty()
                && candidates
                    .iter()
                    .all(|c| learning::string(c, "observation_id") == observation),
            "candidates must share an observation"
        );
        let tx = self.connection.transaction()?;
        let existing: u64 = tx
            .prepare_cached(
                "SELECT COUNT(*) FROM dictionary_learning_jobs WHERE observation_id=?1",
            )?
            .query_row([observation], |r| r.get(0))?;
        // Re-delivered OS observation/IPC notification is idempotent.
        if existing > 0 {
            return Ok(vec![]);
        }
        let backlog: usize = tx
            .prepare_cached(&format!(
                "SELECT COUNT(*) FROM dictionary_learning_jobs WHERE status IN {ACTIVE_STATUSES}"
            ))?
            .query_row([], |r| r.get(0))?;
        if backlog + candidates.len() > MAX_ACTIVE_JOBS {
            // Leave existing reviews and running jobs intact when saturated.
            return Ok(vec![]);
        }
        let mut insert = tx.prepare_cached(
            "INSERT INTO dictionary_learning_jobs(
                id,evidence_json,status,created_at,updated_at,observation_id,candidate_index,
                candidate_count,model,prompt_version,app_name
             ) VALUES(?1,?2,'pending',?3,?3,?4,?5,?6,?7,?8,?9)",
        )?;
        let mut jobs = Vec::with_capacity(candidates.len());
        for (index, evidence) in candidates.iter().enumerate() {
            let id = Uuid::new_v4().to_string();
            let app_name: String = learning::string(evidence, "app_name")
                .trim()
                .chars()
                .take(128)
                .collect();
            insert.execute(params![
                id,
                serde_json::to_string(evidence)?,
                now,
                observation,
                index,
                candidates.len(),
                LEARNING_MODEL,
                LEARNING_PROMPT_VERSION,
                app_name,
            ])?;
            jobs.push(Job {
                id,
                evidence: evidence.clone(),
                status: "pending".into(),
                created_at: now,
                updated_at: now,
                attempt_count: 0,
                next_retry_at: 0.0,
                error: String::new(),
                result: None,
                term_created: false,
                aliases_added: Vec::new(),
                observation_id: observation.into(),
                candidate_index: index as u32,
                candidate_count: candidates.len() as u32,
                notification_emitted: false,
                model: LEARNING_MODEL.into(),
                prompt_version: LEARNING_PROMPT_VERSION,
                apply_origin: "automatic".into(),
                app_name,
            });
        }
        drop(insert);
        tx.commit()?;
        Ok(jobs)
    }
    pub fn claim(&mut self, now: f64) -> Result<Option<Job>> {
        self.prune_if_due(now)?;
        Ok(self
            .connection
            .prepare_cached(
                "UPDATE dictionary_learning_jobs
             SET status='processing',updated_at=?1,attempt_count=attempt_count+1,error=''
             WHERE id=(SELECT id FROM dictionary_learning_jobs
                       WHERE (status IN ('pending','retry') AND next_retry_at<=?1)
                          OR (status='processing' AND updated_at<=?2)
                       ORDER BY created_at,candidate_index,id LIMIT 1)
             RETURNING *",
            )?
            .query_row([now, now - PROCESSING_LEASE_SECONDS], row)
            .optional()?)
    }
    pub(crate) fn owns_claim(&self, job: &Job) -> Result<bool> {
        Ok(self.connection.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM dictionary_learning_jobs WHERE id=?1 AND status='processing' AND attempt_count=?2)",
        )?.query_row(params![job.id, job.attempt_count], |row| row.get(0))?)
    }
    pub fn next_due(&self) -> Result<Option<f64>> {
        Ok(self
            .connection
            .prepare_cached(
                "SELECT MIN(CASE WHEN status='processing' THEN updated_at+?1 ELSE next_retry_at END)
             FROM dictionary_learning_jobs WHERE status IN ('pending','retry','processing')",
            )?
            .query_row([PROCESSING_LEASE_SECONDS], |r| r.get(0))?)
    }
    pub fn failure(&self, job: &Job, error: &str, retryable: bool, now: f64) -> Result<()> {
        let retry = retryable && job.attempt_count < 5;
        let next = now + 2_f64.powi(job.attempt_count.clamp(1, 16) as i32);
        self.connection
            .prepare_cached(
                "UPDATE dictionary_learning_jobs
             SET status=?1,updated_at=?2,next_retry_at=?3,error=?4,
                 evidence_json=CASE WHEN ?5 THEN evidence_json ELSE ?6 END
             WHERE id=?7 AND status='processing' AND attempt_count=?8",
            )?
            .execute(params![
                if retry { "retry" } else { "failed" },
                now,
                next,
                error.chars().take(2000).collect::<String>(),
                retry,
                REDACTED,
                job.id,
                job.attempt_count
            ])?;
        Ok(())
    }
    /// Retire older pending `review` rows whose mapping matches or is covered by
    /// `decision`. Rows are updated to `ignored` rather than deleted so sibling
    /// `candidate_count` notification completeness checks stay intact.
    fn retire_matching_reviews(
        &self,
        exclude_id: &str,
        decision: &Decision,
        reason: &str,
        exact_only: bool,
        now: f64,
    ) -> Result<usize> {
        let reviews = self
            .connection
            .prepare_cached(
                "SELECT * FROM dictionary_learning_jobs WHERE status='review' AND id!=?1",
            )?
            .query_map([exclude_id], row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut retire = self.connection.prepare_cached(
            "UPDATE dictionary_learning_jobs SET status='ignored',updated_at=?1,
                result_json=?2,evidence_json=?3 WHERE id=?4",
        )?;
        let mut retired = 0usize;
        for review in reviews {
            let Some(existing) = &review.result else {
                continue;
            };
            let matched = if exact_only {
                same_mapping(existing, decision)
            } else {
                mapping_covered_by(existing, decision)
            };
            if matched {
                let mut updated = existing.clone();
                updated.action = "ignore".into();
                updated.reason_code = reason.into();
                retire.execute(params![
                    now,
                    serde_json::to_string(&updated)?,
                    REDACTED,
                    review.id
                ])?;
                retired += 1;
            }
        }
        Ok(retired)
    }
    pub fn finish(
        &self,
        id: &str,
        status: &str,
        result: &Decision,
        mutation: Option<&Mutation>,
        now: f64,
    ) -> Result<()> {
        self.prune_if_due(now)?;
        let tx = self.connection.unchecked_transaction()?;
        self.finish_row(id, status, result, mutation, now)?;
        if status == "review" {
            self.retire_matching_reviews(id, result, "superseded_by_newer_review", true, now)?;
        } else if status == "applied" {
            self.retire_matching_reviews(id, result, "superseded_by_applied", false, now)?;
        }
        tx.commit()?;
        Ok(())
    }
    fn finish_row(
        &self,
        id: &str,
        status: &str,
        result: &Decision,
        mutation: Option<&Mutation>,
        now: f64,
    ) -> Result<()> {
        ensure!(
            ["applied", "review", "ignored"].contains(&status),
            "invalid completed learning status"
        );
        self.connection
            .prepare_cached(
                "UPDATE dictionary_learning_jobs SET status=?1,updated_at=?2,result_json=?3,
                term_created=?4,aliases_added_json=?5,error='',evidence_json=?6,
                model=CASE WHEN result_json IS NULL THEN ?7 ELSE model END,
                prompt_version=CASE WHEN result_json IS NULL THEN ?8 ELSE prompt_version END
             WHERE id=?9",
            )?
            .execute(params![
                status,
                now,
                serde_json::to_string(result)?,
                mutation.is_some_and(|m| m.term_created),
                serde_json::to_string(
                    &mutation
                        .map(|m| m.aliases_added.as_slice())
                        .unwrap_or_default()
                )?,
                REDACTED,
                LEARNING_MODEL,
                LEARNING_PROMPT_VERSION,
                id
            ])?;
        Ok(())
    }
    pub fn journal(
        &self,
        id: &str,
        result: &Decision,
        mutation: &Mutation,
        origin: &str,
        now: f64,
    ) -> Result<()> {
        self.connection.prepare_cached(
            "UPDATE dictionary_learning_jobs SET status='applying',updated_at=?1,result_json=?2,
                term_created=?3,aliases_added_json=?4,error='',apply_origin=?5 WHERE id=?6",
        )?.execute(params![
                now,
                serde_json::to_string(result)?,
                mutation.term_created,
                serde_json::to_string(&mutation.aliases_added)?,
                origin,
                id
            ],
        )?;
        Ok(())
    }
    pub fn authorize(
        &mut self,
        job: &Job,
        decision: Decision,
        now: f64,
        same_identity: impl Fn(&str, &str) -> bool,
    ) -> Result<Decision> {
        if decision.action == "ignore" {
            return Ok(decision);
        }
        // Guard ordinary Chinese homophone swaps before any automatic branch so
        // they cannot auto-promote even after repeated independent occurrences.
        if decision
            .aliases
            .iter()
            .any(|alias| learning::is_common_homophone_pair(alias, &decision.term))
        {
            return Ok(Decision {
                action: "review".into(),
                reason_code: "common_word_guard".into(),
                ..decision
            });
        }
        let recording = learning::string(&job.evidence, "recording_id");
        let source = if recording.is_empty() {
            format!("observation:{}", job.observation_id)
        } else {
            format!("recording:{recording}")
        };
        let source = format!("{:x}", Sha256::digest(source.as_bytes()));
        let term = learning::fold(&decision.term);
        let mut count = u64::MAX;
        let mut suppressed = false;
        let mut conflict = false;
        let tx = self.connection.transaction()?;
        {
            let mut insert = tx.prepare_cached(
                "INSERT OR IGNORE INTO dictionary_learning_confirmations(alias,term,source_id,created_at)
                 VALUES(?1,?2,?3,?4)",
            )?;
            let mut confirmations = tx.prepare_cached(
                "SELECT COUNT(*) FROM dictionary_learning_confirmations WHERE alias=?1 AND term=?2",
            )?;
            let mut suppression = tx.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM dictionary_learning_suppressed WHERE alias=?1 AND term=?2)",
            )?;
            let mut conflicts = tx.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM dictionary_learning_confirmations WHERE alias=?1 AND term!=?2)",
            )?;
            for alias in &decision.aliases {
                let alias = learning::fold(alias);
                insert.execute(params![alias, term, source, now])?;
                count = count.min(confirmations.query_row(params![alias, term], |r| r.get(0))?);
                suppressed |=
                    suppression.query_row(params![alias, term], |r| r.get::<_, bool>(0))?;
                conflict |= conflicts.query_row(params![alias, term], |r| r.get::<_, bool>(0))?;
            }
        }
        tx.commit()?;
        let fast = decision.action == "add"
            && decision
                .aliases
                .iter()
                .all(|a| same_identity(a, &decision.term));
        let (action, reason) = if suppressed {
            ("review", "previously_rejected")
        } else if conflict {
            ("review", "conflicting_corrections")
        } else if fast {
            ("add", "same_term_correction")
        } else if count >= 2 {
            ("add", "repeated_correction")
        } else {
            ("review", "awaiting_independent_correction")
        };
        Ok(Decision {
            action: action.into(),
            reason_code: reason.into(),
            ..decision
        })
    }
    /// Return confirmation metadata using one query for the whole UI batch.
    pub fn review_metadata_batch<'a>(
        &self,
        jobs: impl IntoIterator<Item = &'a Job>,
    ) -> Result<ReviewMetadata> {
        let mut mappings = Vec::new();
        for job in jobs {
            if let Some(decision) = job.result.as_ref().filter(|d| !d.term.trim().is_empty()) {
                let term = learning::fold(&decision.term);
                for alias in &decision.aliases {
                    mappings.push(json!([
                        job.id,
                        learning::fold(alias),
                        term,
                        decision.reason_code == "conflicting_corrections"
                    ]));
                }
            }
        }
        if mappings.is_empty() {
            return Ok(Default::default());
        }
        let mut statement = self.connection.prepare_cached(
            "WITH mappings AS (
                SELECT key AS ordinal, value->>0 AS id, value->>1 AS alias,
                       value->>2 AS term, value->>3 AS conflict
                FROM json_each(?1)
             )
             SELECT m.id,
                    (SELECT COUNT(*) FROM dictionary_learning_confirmations c
                     WHERE c.alias=m.alias AND c.term=m.term),
                    CASE WHEN m.conflict THEN (
                        SELECT c.term FROM dictionary_learning_confirmations c
                        WHERE c.alias=m.alias AND c.term!=m.term ORDER BY c.created_at DESC LIMIT 1
                    ) END
             FROM mappings m ORDER BY m.ordinal",
        )?;
        let mut output = std::collections::HashMap::new();
        for result in statement.query_map([serde_json::to_string(&mappings)?], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, u64>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })? {
            let (id, count, conflict) = result?;
            let entry = output.entry(id).or_insert((count, None));
            entry.0 = entry.0.min(count);
            if entry.1.is_none() {
                entry.1 = conflict;
            }
        }
        Ok(output)
    }
    pub fn review_metadata(&self, job: &Job) -> Result<(u64, Option<String>)> {
        Ok(self
            .review_metadata_batch(std::slice::from_ref(job))?
            .remove(&job.id)
            .unwrap_or_default())
    }
    pub fn suppress(&mut self, decision: &Decision) -> Result<()> {
        let tx = self.connection.unchecked_transaction()?;
        self.suppress_rows(decision)?;
        tx.commit()?;
        Ok(())
    }
    fn suppress_rows(&self, decision: &Decision) -> Result<()> {
        let term = learning::fold(&decision.term);
        let mut insert = self.connection.prepare_cached(
            "INSERT OR IGNORE INTO dictionary_learning_suppressed(alias,term) VALUES(?1,?2)",
        )?;
        for alias in &decision.aliases {
            insert.execute(params![learning::fold(alias), term])?;
        }
        Ok(())
    }
    pub fn apply(
        &self,
        job: &Job,
        decision: &Decision,
        dictionary: &mut Dictionary,
        origin: &str,
        now: f64,
    ) -> Result<()> {
        self.apply_with_supersession(job, decision, dictionary, origin, now, None)
    }

    fn apply_with_supersession(
        &self,
        job: &Job,
        decision: &Decision,
        dictionary: &mut Dictionary,
        origin: &str,
        now: f64,
        previous: Option<&Decision>,
    ) -> Result<()> {
        self.prune_if_due(now)?;
        if job.status == "processing" {
            ensure!(self.owns_claim(job)?, "learning processing lease expired");
        }
        // Legacy rows carry a decision but no identity proof. Stage a fresh
        // edit so only the aliases and terms this replay creates are undoable.
        let persisted = job.result.as_ref().filter(|_| job.status == "processing");
        let decision = persisted.unwrap_or(decision);
        let origin = persisted.map_or(origin, |_| job.apply_origin.as_str());
        let (mutation, edit) = dictionary.plan_add(&decision.term, &json!(decision.aliases))?;
        dictionary.validate_edit(&edit)?;
        dictionary.ensure_identities()?;
        let staged = StagedMutation::Apply {
            edit,
            previous: previous.cloned(),
        };
        let tx = self.connection.unchecked_transaction()?;
        self.journal(&job.id, decision, &mutation, origin, now)?;
        self.stage(&job.id, &staged)?;
        tx.commit()?;
        self.replay(&job.id, staged, dictionary, now)?;
        Ok(())
    }

    fn finish_apply(
        &self,
        job: &Job,
        decision: &Decision,
        mutation: &Mutation,
        ownership: Option<&UndoIdentity>,
        previous: Option<&Decision>,
        now: f64,
    ) -> Result<()> {
        self.finish_row(
            &job.id,
            "applied",
            decision,
            ownership.map(|_| mutation),
            now,
        )?;
        if let Some(ownership) = ownership {
            self.connection.execute(
                "INSERT OR REPLACE INTO dictionary_learning_ownership VALUES(?1,?2,?3)",
                params![
                    job.id,
                    ownership.entry.to_string(),
                    serde_json::to_string(ownership)?
                ],
            )?;
        }
        self.retire_matching_reviews(&job.id, decision, "superseded_by_applied", false, now)?;
        if let Some(previous) = previous {
            self.retire_matching_reviews(&job.id, previous, "superseded_by_applied", true, now)?;
        }
        Ok(())
    }

    fn stage(&self, id: &str, mutation: &StagedMutation) -> Result<()> {
        self.connection.execute(
            "INSERT INTO dictionary_mutations VALUES(?1,?2)",
            params![id, serde_json::to_string(mutation)?],
        )?;
        Ok(())
    }

    fn replay(
        &self,
        id: &str,
        staged: StagedMutation,
        dictionary: &mut Dictionary,
        now: f64,
    ) -> Result<usize> {
        let mut superseded = 0;
        match staged {
            StagedMutation::Apply { edit, previous } => {
                let job = self.get(id)?.context("missing journaled learning job")?;
                let decision = job
                    .result
                    .as_ref()
                    .context("missing journaled learning decision")?;
                let mutation = Mutation {
                    term: decision.term.clone(),
                    term_created: job.term_created,
                    aliases_added: job.aliases_added.clone(),
                };
                let installed = dictionary.apply_edit(&edit)?;
                let tx = self.connection.unchecked_transaction()?;
                if installed {
                    let ownership = (mutation.term_created || !mutation.aliases_added.is_empty())
                        .then(|| UndoIdentity::capture(&edit.after, &mutation));
                    self.finish_apply(
                        &job,
                        decision,
                        &mutation,
                        ownership.as_ref(),
                        previous.as_ref(),
                        now,
                    )?;
                } else {
                    // An external edit superseded the staged entry. Keep the
                    // user-owned entry and never attach undo to it.
                    self.finish_row(
                        id,
                        "ignored",
                        &Decision::ignore("dictionary_conflict"),
                        None,
                        now,
                    )?;
                }
                self.clear_stage(id)?;
                tx.commit()?;
            }
            StagedMutation::Rename(edit) => {
                let installed = dictionary.apply_edit(&edit)?;
                let tx = self.connection.unchecked_transaction()?;
                if installed && let Some(before) = &edit.before {
                    superseded = self.release_rename_ownership(
                        &before.entry.term,
                        Some(before.identity.id),
                        now,
                    )?;
                }
                self.clear_stage(id)?;
                tx.commit()?;
            }
        }
        Ok(superseded)
    }

    fn clear_stage(&self, id: &str) -> Result<()> {
        self.connection
            .execute("DELETE FROM dictionary_mutations WHERE id=?1", [id])?;
        Ok(())
    }

    pub(crate) fn recover_dictionary(
        &mut self,
        dictionary: &mut Dictionary,
        now: f64,
    ) -> Result<()> {
        let staged = self
            .connection
            .prepare_cached("SELECT id,staged_json FROM dictionary_mutations ORDER BY rowid")?
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, json) in staged {
            let replay = serde_json::from_str(&json)
                .map_err(|_| InvalidDictionaryEdit::invalid_stage().into())
                .and_then(|stage| self.replay(&id, stage, dictionary, now));
            match replay {
                Ok(_) => {}
                Err(error) if error.is::<InvalidDictionaryEdit>() => {
                    let tx = self.connection.unchecked_transaction()?;
                    let count = self.connection.execute(
                        "UPDATE dictionary_learning_jobs
                         SET status='failed',updated_at=?1,error=?2,evidence_json=?3,
                             term_created=0,aliases_added_json='[]'
                         WHERE id=?4 AND status='applying'",
                        params![now, error.to_string(), REDACTED, id],
                    )?;
                    self.clear_stage(&id)?;
                    tx.commit()?;
                    if count == 0 {
                        eprintln!("Discarded invalid staged dictionary rename {id}: {error}");
                    }
                }
                Err(error) => return Err(error),
            }
        }
        self.recover_undos(dictionary, now)
    }

    pub fn update_dictionary(
        &mut self,
        dictionary: &mut Dictionary,
        old_term: &str,
        term: &str,
        raw_aliases: &Value,
        expected: Option<&[String]>,
        now: f64,
    ) -> Result<usize> {
        if term.trim() == old_term {
            dictionary.update(old_term, term, raw_aliases, expected)?;
            return Ok(0);
        }
        let edit = dictionary.plan_update(old_term, term, raw_aliases, expected)?;
        dictionary.validate_edit(&edit)?;
        dictionary.ensure_identities()?;
        let id = Uuid::new_v4().to_string();
        let staged = StagedMutation::Rename(edit);
        self.stage(&id, &staged)?;
        self.replay(&id, staged, dictionary, now)
    }
    pub fn approve(&self, id: &str, dictionary: &mut Dictionary, now: f64) -> Result<bool> {
        self.approve_with_override(id, dictionary, None, None, now)
    }
    pub fn approve_with_override(
        &self,
        id: &str,
        dictionary: &mut Dictionary,
        override_term: Option<&str>,
        override_aliases: Option<&Value>,
        now: f64,
    ) -> Result<bool> {
        let Some(job) = self
            .get(id)?
            .filter(|j| j.status == "review" && j.result.is_some())
        else {
            return Ok(false);
        };
        let original = job.result.clone().unwrap();
        let mut decision = original.clone();
        if let Some(term) = override_term {
            let clean = term.trim();
            ensure!(!clean.is_empty(), "term is required");
            decision.term = clean.into();
        }
        if let Some(raw_aliases) = override_aliases {
            decision.aliases = crate::dictionary::aliases(raw_aliases);
        }
        decision.aliases.retain(|alias| alias != &decision.term);
        let previous = (!same_mapping(&original, &decision)).then_some(&original);
        self.apply_with_supersession(&job, &decision, dictionary, "review", now, previous)?;
        Ok(true)
    }
    pub fn supersede_renamed_term(&mut self, old_term: &str, now: f64) -> Result<usize> {
        let tx = self.connection.unchecked_transaction()?;
        let updated = self.release_rename_ownership(old_term, None, now)?;
        tx.commit()?;
        Ok(updated)
    }

    fn release_rename_ownership(
        &self,
        old_term: &str,
        entry_id: Option<Uuid>,
        now: f64,
    ) -> Result<usize> {
        let jobs = self
            .connection
            .prepare_cached("SELECT * FROM dictionary_learning_jobs WHERE status='applied'")?
            .query_map([], row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let entry_id = entry_id.map(|id| id.to_string());
        let mut supersede = self.connection.prepare_cached(
            "UPDATE dictionary_learning_jobs SET term_created=0,aliases_added_json='[]',updated_at=?1 WHERE id=?2",
        )?;
        let mut owned = self
            .connection
            .prepare_cached("SELECT entry_id FROM dictionary_learning_ownership WHERE job_id=?1")?;
        let mut clear = self
            .connection
            .prepare_cached("DELETE FROM dictionary_learning_ownership WHERE job_id=?1")?;
        let mut updated = 0usize;
        for job in jobs {
            if !job.term_created && job.aliases_added.is_empty() {
                continue;
            }
            let owner: Option<String> = owned.query_row([&job.id], |row| row.get(0)).optional()?;
            let matching = match (&entry_id, owner) {
                (Some(id), Some(owner)) => *id == owner,
                _ => job
                    .result
                    .as_ref()
                    .is_some_and(|decision| decision.term == old_term),
            };
            if matching {
                supersede.execute(params![now, job.id])?;
                clear.execute([&job.id])?;
                updated += 1;
            }
        }
        Ok(updated)
    }
    pub fn clear_history(&mut self) -> Result<usize> {
        let deleted = self.connection.execute(
            "DELETE FROM dictionary_learning_jobs \
             WHERE status IN ('ignored','reverted','failed') \
               AND (observation_id='' OR NOT EXISTS ( \
                 SELECT 1 FROM dictionary_learning_jobs j2 \
                 WHERE j2.observation_id=dictionary_learning_jobs.observation_id \
                   AND j2.status IN ('pending','processing','retry','applying','reverting') \
               ))",
            [],
        )?;
        Ok(deleted)
    }
    pub fn reject(&mut self, id: &str, now: f64) -> Result<bool> {
        let tx = self.connection.unchecked_transaction()?;
        let rejected = self.reject_row(id, now)?;
        tx.commit()?;
        Ok(rejected)
    }
    fn reject_row(&self, id: &str, now: f64) -> Result<bool> {
        let Some(job) = self
            .get(id)?
            .filter(|j| j.status == "review" && j.result.is_some())
        else {
            return Ok(false);
        };
        let result = job.result.clone().unwrap();
        self.suppress_rows(&result)?;
        self.finish_row(id, "ignored", &result, None, now)?;
        self.retire_matching_reviews(id, &result, "superseded_by_rejected", true, now)?;
        Ok(true)
    }
    pub fn reject_many(&mut self, ids: &[String], now: f64) -> Result<usize> {
        let tx = self.connection.unchecked_transaction()?;
        let mut statement = tx.prepare_cached(
            "SELECT id,result_json FROM dictionary_learning_jobs WHERE status='review' AND result_json IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut reviews = HashMap::new();
        for row in rows {
            let (id, decision) = row?;
            let decision: Decision = serde_json::from_str(&decision)?;
            let signature = mapping_signature(&decision);
            reviews.insert(id, (decision, signature));
        }
        drop(statement);

        let mut resolved = HashSet::new();
        let mut retired = 0;
        for id in ids {
            let Some((decision, signature)) = reviews.get(id) else {
                continue;
            };
            let valid_mapping = !signature.0.is_empty() && !signature.1.is_empty();
            if valid_mapping && !resolved.insert(signature.clone()) {
                continue;
            }
            self.suppress_rows(decision)?;
            self.finish_row(id, "ignored", decision, None, now)?;
            reviews.remove(id);
            retired += 1;
        }

        let mut retire = tx.prepare_cached(
            "UPDATE dictionary_learning_jobs SET status='ignored',updated_at=?1,
                result_json=?2,evidence_json=?3 WHERE id=?4",
        )?;
        for (id, (mut decision, signature)) in reviews {
            if resolved.contains(&signature) {
                decision.action = "ignore".into();
                decision.reason_code = "superseded_by_rejected".into();
                retire.execute(params![
                    now,
                    serde_json::to_string(&decision)?,
                    REDACTED,
                    id
                ])?;
            }
        }
        drop(retire);
        tx.commit()?;
        Ok(retired)
    }
    pub fn undo(&mut self, id: &str, dictionary: &mut Dictionary, now: f64) -> Result<bool> {
        let Some(job) = self.get(id)?.filter(|j| {
            ["applied", "reverting"].contains(&j.status.as_str()) && j.result.is_some()
        }) else {
            return Ok(false);
        };
        let result = job.result.as_ref().unwrap();
        let tx = self.connection.unchecked_transaction()?;
        self.suppress_rows(result)?;
        tx.prepare_cached(
            "UPDATE dictionary_learning_jobs SET status='reverting',updated_at=?1 WHERE id=?2",
        )?
        .execute(params![now, id])?;
        tx.commit()?;
        let undo: Option<String> = self
            .connection
            .prepare_cached("SELECT undo_json FROM dictionary_learning_ownership WHERE job_id=?1")?
            .query_row([id], |row| row.get(0))
            .optional()?;
        if let Some(undo) = undo {
            dictionary.undo_identified(&serde_json::from_str(&undo)?)?;
        }
        self.connection
            .prepare_cached(
                "UPDATE dictionary_learning_jobs SET status='reverted',updated_at=?1 WHERE id=?2",
            )?
            .execute(params![now, id])?;
        Ok(true)
    }
    pub fn recover_undos(&mut self, dictionary: &mut Dictionary, now: f64) -> Result<()> {
        let ids = self
            .connection
            .prepare_cached("SELECT id FROM dictionary_learning_jobs WHERE status='reverting'")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in ids {
            self.undo(&id, dictionary, now)?;
        }
        Ok(())
    }
    pub fn claim_notification(&mut self, observation: &str) -> Result<Option<Vec<String>>> {
        if observation.is_empty() {
            return Ok(None);
        }
        let tx = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let rows = tx
            .prepare_cached(
                "SELECT * FROM dictionary_learning_jobs WHERE observation_id=?1 ORDER BY candidate_index,created_at,id",
            )?
            .query_map([observation], row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if rows.is_empty()
            || rows.iter().any(|j| {
                j.notification_emitted
                    || !["applied", "review", "ignored", "failed", "reverted"]
                        .contains(&j.status.as_str())
            })
            || rows.len()
                != rows
                    .iter()
                    .map(|j| j.candidate_count as usize)
                    .max()
                    .unwrap_or(0)
        {
            return Ok(None);
        }
        tx.prepare_cached(
            "UPDATE dictionary_learning_jobs SET notification_emitted=1 WHERE observation_id=?1",
        )?
        .execute([observation])?;
        tx.commit()?;
        let mut terms = Vec::new();
        for job in rows {
            if job.status == "applied"
                && job.apply_origin == "automatic"
                && (job.term_created || !job.aliases_added.is_empty())
                && let Some(decision) = job.result
                && !terms.contains(&decision.term)
            {
                terms.push(decision.term);
            }
        }
        Ok(Some(terms))
    }
}

pub(crate) fn retryable(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        if let Some(error) = cause.downcast_ref::<rusqlite::Error>()
            && let Some(code) = error.sqlite_error_code()
        {
            use rusqlite::ErrorCode::*;
            return matches!(
                code,
                DatabaseBusy | DatabaseLocked | SystemIoFailure | DiskFull | CannotOpen
            );
        }
        if let Some(error) = cause.downcast_ref::<reqwest::Error>() {
            return error.is_timeout()
                || error.is_connect()
                || error.is_body()
                || error.status().is_some_and(|status| {
                    matches!(
                        status.as_u16(),
                        408 | 409 | 425 | 429 | 500 | 502 | 503 | 504
                    )
                });
        }
        if let Some(error) = cause.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind::*;
            return matches!(
                error.kind(),
                Interrupted | WouldBlock | TimedOut | StorageFull
            );
        }
        cause.is::<tokio::time::error::Elapsed>()
            || cause.is::<crate::persistence::DirectorySyncFailed>()
    })
}

/// Keep transport errors typed through classification, with the same proxy,
/// TLS and bounded JSON contract used by the other provider requests.
pub(crate) async fn classify(
    provider: &crate::provider::Provider,
    evidence: &Value,
    embeddings: Option<&crate::embedding::EmbeddingIndex>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Decision> {
    let user_payload =
        learning::classification_payload_with_embeddings(evidence, &provider.entries, embeddings);
    let request = json!({
        "model": LEARNING_MODEL,
        "messages": [
            {"role":"system","content":crate::catalog::CONTRACT["learning_prompt"]},
            {"role":"user","content":serde_json::to_string(&user_payload)?}
        ],
        "temperature":0,"max_tokens":256,"stream":false,
        "response_format":{"type":"json_object"},"enable_thinking":false
    });
    let mut client = reqwest::Client::builder()
        .use_preconfigured_tls(vocal_more_core::protocol::tls_config()?)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30));
    if provider.endpoints.fixture {
        client = client.no_proxy();
    } else if let Some(proxy) = provider
        .config
        .get("network.proxy_url")
        .as_str()
        .filter(|p| !p.is_empty())
    {
        client = client.proxy(reqwest::Proxy::all(proxy).context("invalid learning proxy")?);
    }
    let mut request = client
        .build()?
        .post(format!(
            "{}/compatible-mode/v1/chat/completions",
            provider.http_base_url()
        ))
        .json(&request);
    if let Some(key) = provider.api_key()? {
        request = request.bearer_auth(key);
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => anyhow::bail!("dictionary learning cancelled"),
        response = async {
            let mut response = request.send().await.context("dictionary learning connection failed")?
                .error_for_status().context("dictionary learning HTTP request failed")?;
            ensure!(response.status().is_success(), "unexpected dictionary learning HTTP status");
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.context("dictionary learning response interrupted")? {
                ensure!(bytes.len().saturating_add(chunk.len()) <= 1024 * 1024, "dictionary learning response exceeds size limit");
                bytes.extend_from_slice(&chunk);
            }
            let response: Value = serde_json::from_slice(&bytes).context("dictionary learning returned invalid JSON")?;
            ensure!(response.get("error").is_none()
                && response.get("code").is_none_or(|code| code.is_null() || code == ""),
                "dictionary learning provider rejected the request");
            let choice = &response["choices"][0];
            ensure!(choice["finish_reason"].as_str().is_none_or(|reason| matches!(reason, "stop" | "" | "null")),
                "dictionary learning response did not complete");
            let content = &choice["message"]["content"];
            match content {
                Value::String(text) => learning::parse_model_response(text),
                Value::Array(parts) => {
                    let text: String = parts.iter().filter_map(|part| part.as_str().or_else(|| part["text"].as_str())).collect();
                    learning::parse_model_response(&text)
                }
                _ => anyhow::bail!("dictionary learning response has no text"),
            }
        } => response,
    }
}

#[derive(Clone)]
pub struct DictionarySnapshot {
    pub entries: std::sync::Arc<[crate::dictionary::Entry]>,
    pub compiled: std::sync::Arc<crate::dictionary::CompiledDictionary>,
}

impl From<&Dictionary> for DictionarySnapshot {
    fn from(dictionary: &Dictionary) -> Self {
        Self {
            entries: dictionary.entries.clone(),
            compiled: dictionary.compiled.clone(),
        }
    }
}

pub struct DictionarySyncOutcome {
    pub snapshot: DictionarySnapshot,
    pub crdt: DictionaryCrdt,
    pub clock: HlcClock,
    pub local_changed: bool,
    pub crdt_changed: bool,
    pub applied_through_seq: u64,
}

fn entries_semantically_equal(current: &[Entry], projected: &[Entry]) -> bool {
    if current.len() != projected.len() {
        return false;
    }
    let proj_by_term: HashMap<&str, &Entry> = projected
        .iter()
        .map(|entry| (entry.term.as_str(), entry))
        .collect();
    if proj_by_term.len() != projected.len() {
        return false;
    }
    let mut seen_terms = HashSet::with_capacity(current.len());
    for entry in current {
        if !seen_terms.insert(entry.term.as_str()) {
            return false;
        }
        let Some(proj) = proj_by_term.get(entry.term.as_str()) else {
            return false;
        };
        if entry.aliases.len() != proj.aliases.len() {
            return false;
        }
        let cur_aliases: HashSet<&str> = entry.aliases.iter().map(String::as_str).collect();
        if cur_aliases.len() != entry.aliases.len() {
            return false;
        }
        if !proj
            .aliases
            .iter()
            .all(|alias| cur_aliases.contains(alias.as_str()))
        {
            return false;
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
pub fn reconcile_dictionary_sync(
    store: &mut LearningStore,
    dictionary: &mut Dictionary,
    mut local_crdt: DictionaryCrdt,
    remote: DictionaryCrdt,
    is_bootstrap: bool,
    discard_pending_deltas: bool,
    applied_delta_seq: u64,
    mut clock: HlcClock,
    now_ms: u64,
) -> Result<DictionarySyncOutcome> {
    store.recover_dictionary(dictionary, now_ms as f64 / 1000.0)?;
    let applied_through_seq = dictionary.sync_revision();

    let mut crdt_changed = false;
    if !discard_pending_deltas && !is_bootstrap {
        let deltas: Vec<DictionarySyncDelta> = dictionary
            .pending_sync_deltas_after(applied_delta_seq)
            .into_iter()
            .map(|(_, delta)| delta)
            .collect();
        if !deltas.is_empty() {
            crdt_changed |= apply_dictionary_sync_deltas(
                &mut local_crdt,
                &deltas,
                &dictionary.entries,
                &mut clock,
                now_ms,
            );
        }
    }

    crdt_changed |= local_crdt.merge(&remote);
    if let Some(max_remote) = remote.max_stamp() {
        clock.observe(max_remote, now_ms);
    }
    if is_bootstrap {
        crdt_changed |=
            local_crdt.reconcile_local_entries(&dictionary.entries, true, &mut clock, now_ms);
    }

    let projected = local_crdt.project_entries();
    let local_changed = !entries_semantically_equal(&dictionary.entries, &projected);
    if local_changed {
        dictionary.replace(projected)?;
    }

    if discard_pending_deltas || is_bootstrap {
        dictionary.clear_pending_sync_deltas();
    } else {
        dictionary.prune_sync_deltas_through(applied_delta_seq);
    }

    Ok(DictionarySyncOutcome {
        snapshot: DictionarySnapshot::from(&*dictionary),
        crdt: local_crdt,
        clock,
        local_changed,
        crdt_changed,
        applied_through_seq,
    })
}

type Operation = Box<dyn FnOnce(&mut LearningStore, &mut Dictionary) + Send>;

/// SQLite and dictionary.yaml share a FIFO owner. Reply receivers can be
/// dropped without cancelling an admitted operation or its journal sequence.
pub struct LearningWorker {
    sender: Option<std::sync::mpsc::Sender<Operation>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LearningWorker {
    pub async fn open(dir: std::path::PathBuf, now: f64) -> Result<(Self, DictionarySnapshot)> {
        let (sender, receiver) = std::sync::mpsc::channel::<Operation>();
        let (ready, opened) = tokio::sync::oneshot::channel();
        let thread = std::thread::Builder::new()
            .name("vocal-more-learning-db".into())
            .spawn(move || {
                let result = (|| -> Result<(LearningStore, Dictionary)> {
                    let mut dictionary = Dictionary::open(&dir.join("dictionary.yaml"))?;
                    let mut store =
                        LearningStore::open(&dir.join("dictionary-learning.sqlite3"), now)?;
                    store.recover_dictionary(&mut dictionary, now)?;
                    Ok((store, dictionary))
                })();
                let (mut store, mut dictionary) = match result {
                    Ok(pair) => pair,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                if ready
                    .send(Ok(DictionarySnapshot::from(&dictionary)))
                    .is_ok()
                {
                    let started = std::time::Instant::now();
                    let mut next = started + MAINTENANCE_INTERVAL;
                    loop {
                        match receiver
                            .recv_timeout(next.saturating_duration_since(std::time::Instant::now()))
                        {
                            Ok(operation) => operation(&mut store, &mut dictionary),
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        }
                        let clock = std::time::Instant::now();
                        if clock >= next {
                            if let Err(error) =
                                store.prune_if_due(now + (clock - started).as_secs_f64())
                            {
                                eprintln!("Dictionary learning maintenance failed: {error}");
                            }
                            next = clock + MAINTENANCE_INTERVAL;
                        }
                    }
                }
            })?;
        let worker = Self {
            sender: Some(sender),
            thread: Some(thread),
        };
        Ok((worker, opened.await??))
    }

    pub fn submit<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut LearningStore, &mut Dictionary) -> T + Send + 'static,
    ) -> Result<tokio::sync::oneshot::Receiver<T>> {
        let (reply, receipt) = tokio::sync::oneshot::channel();
        self.enqueue(move |store, dictionary| {
            let _ = reply.send(operation(store, dictionary));
        })?;
        Ok(receipt)
    }

    pub fn reconcile_sync(
        &self,
        local_crdt: DictionaryCrdt,
        remote: DictionaryCrdt,
        is_bootstrap: bool,
        clock: HlcClock,
        now_ms: u64,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<DictionarySyncOutcome>>> {
        self.submit(move |store, dictionary| {
            reconcile_dictionary_sync(
                store,
                dictionary,
                local_crdt,
                remote,
                is_bootstrap,
                is_bootstrap,
                0,
                clock,
                now_ms,
            )
        })
    }

    pub fn drain_pending_sync_deltas(
        &self,
    ) -> Result<tokio::sync::oneshot::Receiver<Vec<DictionarySyncDelta>>> {
        self.submit(|_store, dictionary| dictionary.take_pending_sync_deltas())
    }

    pub fn enqueue(
        &self,
        operation: impl FnOnce(&mut LearningStore, &mut Dictionary) + Send + 'static,
    ) -> Result<()> {
        self.sender
            .as_ref()
            .context("learning worker is closed")?
            .send(Box::new(operation))
            .map_err(|_| anyhow::anyhow!("learning worker stopped"))
    }

    pub async fn close(&mut self) -> Result<()> {
        self.sender.take();
        if let Some(thread) = self.thread.take() {
            tokio::task::spawn_blocking(move || thread.join())
                .await?
                .map_err(|_| anyhow::anyhow!("learning worker panicked"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decision(term: &str, alias: &str) -> Decision {
        Decision {
            action: "add".into(),
            term: term.into(),
            aliases: vec![alias.into()],
            confidence: 1.0,
            reason_code: String::new(),
            term_type: "technical_term".into(),
        }
    }

    fn enqueue(store: &mut LearningStore, observation: &str, now: f64) -> Result<Job> {
        Ok(store
            .enqueue(&[json!({"observation_id":observation})], now)?
            .remove(0))
    }

    fn near_limit_dictionary(path: &Path) -> Result<Dictionary> {
        let make =
            |term: String| json!({"term":term,"_identity":{"id":Uuid::new_v4(),"aliases":{}}});
        let short = make("old".into());
        let initial = crate::persistence::encode_yaml(&json!({"entries":[short]}))?.len();
        let entry_bytes = crate::persistence::encode_yaml(&json!({
            "entries":[short, make("x".repeat(1000))]
        }))?
        .len()
            - initial;
        let limit = crate::persistence::MAX_DOCUMENT_BYTES as usize;
        let full_entries = (limit - initial - 128) / entry_bytes;
        let mut entries = vec![short];
        entries.extend((0..full_entries).map(|i| make(format!("{i:04}{}", "x".repeat(996)))));
        let left = limit - initial - full_entries * entry_bytes;
        if left > 128 {
            let padding = (left - 128).min(1000);
            entries.push(make(format!("p{}", "x".repeat(padding - 1))));
        }
        let encoded = crate::persistence::encode_yaml(&json!({"entries":entries}))?;
        assert!(limit - encoded.len() < 500);
        std::fs::write(path, encoded)?;
        Dictionary::open(path)
    }

    #[test]
    fn oversized_dictionary_is_rejected_before_staging_and_old_bad_stages_are_retired() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("dictionary.yaml");
        let db = dir.path().join("learning.sqlite3");
        let mut dictionary = near_limit_dictionary(&path)?;
        let mut store = LearningStore::open(&db, 0.0)?;
        let job = enqueue(&mut store, "oversize", 0.0)?;
        let choice = decision(&format!("new{}", "y".repeat(996)), "alias");
        let renamed = format!("rename{}", "z".repeat(990));
        let before = std::fs::read(&path)?;
        let staged_count = |store: &LearningStore| -> Result<u64> {
            Ok(store.connection.query_row(
                "SELECT COUNT(*) FROM dictionary_mutations",
                [],
                |row| row.get(0),
            )?)
        };
        assert!(
            store
                .apply(&job, &choice, &mut dictionary, "automatic", 1.0)
                .unwrap_err()
                .is::<InvalidDictionaryEdit>()
        );
        assert!(
            store
                .update_dictionary(&mut dictionary, "old", &renamed, &Value::Null, None, 1.0)
                .unwrap_err()
                .is::<InvalidDictionaryEdit>()
        );
        assert_eq!(staged_count(&store)?, 0);
        assert_eq!(std::fs::read(&path)?, before);
        assert_eq!(store.get(&job.id)?.unwrap().status, "pending");

        // Simulate a stage written by a version that did not preflight YAML.
        let (mutation, edit) = dictionary.plan_add(&choice.term, &json!(choice.aliases))?;
        store.journal(&job.id, &choice, &mutation, "automatic", 1.0)?;
        store.stage(
            &job.id,
            &StagedMutation::Apply {
                edit,
                previous: None,
            },
        )?;
        let rename = dictionary.plan_update("old", &renamed, &Value::Null, None)?;
        store.stage("old-rename-stage", &StagedMutation::Rename(rename))?;
        drop(store);
        for current_time in [2.0, 3.0] {
            let mut store = LearningStore::open(&db, current_time)?;
            let mut dictionary = Dictionary::open(&path)?;
            store.recover_dictionary(&mut dictionary, current_time)?;
            assert_eq!(staged_count(&store)?, 0);
            let job = store.get(&job.id)?.unwrap();
            assert_eq!(job.status, "failed");
            assert!(job.error.contains("2 MiB"));
            assert_eq!(dictionary.entries[0].term, "old");
        }
        assert_eq!(std::fs::read(&path)?, before);
        Ok(())
    }

    #[test]
    fn legacy_replay_undo_owns_only_ids_it_added_to_a_rebuilt_term() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("dictionary.yaml");
        let db = dir.path().join("learning.sqlite3");
        let mut store = LearningStore::open(&db, 0.0)?;
        let job = enqueue(&mut store, "legacy", 0.0)?;
        let mut decision = decision("GitHub", "github");
        decision.aliases.push("git hub".into());
        let mut dictionary = Dictionary::open(&path)?;
        dictionary.add_journaled("GitHub", &json!(decision.aliases), |mutation| {
            store.journal(&job.id, &decision, mutation, "automatic", 0.0)
        })?;
        dictionary.remove("GitHub")?;
        dictionary.add("GitHub", &json!(["github"]))?;
        drop(store);
        drop(dictionary);

        let mut dictionary = Dictionary::open(&path)?;
        let mut store = LearningStore::open(&db, 1.0)?;
        let replayed = store.claim(1.0)?.unwrap();
        assert!(replayed.term_created);
        store.apply(&replayed, &decision, &mut dictionary, "automatic", 1.0)?;
        let applied = store.get(&job.id)?.unwrap();
        assert!(!applied.term_created);
        assert_eq!(applied.aliases_added, ["git hub"]);
        assert!(store.undo(&job.id, &mut dictionary, 2.0)?);
        assert_eq!(dictionary.entries[0].term, "GitHub");
        assert_eq!(dictionary.entries[0].aliases, ["github"]);
        Ok(())
    }

    #[test]
    fn expired_processing_claim_is_reassigned_and_stale_completion_is_ignored() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = LearningStore::open(&dir.path().join("learning.sqlite3"), 0.0)?;
        enqueue(&mut store, "lease", 0.0)?;
        let first = store.claim(1.0)?.unwrap();
        assert_eq!(store.next_due()?, Some(1.0 + PROCESSING_LEASE_SECONDS));
        assert!(store.claim(PROCESSING_LEASE_SECONDS)?.is_none());
        let second = store.claim(1.0 + PROCESSING_LEASE_SECONDS)?.unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(second.attempt_count, first.attempt_count + 1);
        store.failure(&first, "late completion", true, 122.0)?;
        assert!(store.owns_claim(&second)?);
        assert!(!store.owns_claim(&first)?);
        assert!(retryable(
            &rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                None
            )
            .into()
        ));
        assert!(!retryable(&anyhow::anyhow!(
            "unrelated data includes 429 and timed out"
        )));
        Ok(())
    }

    #[test]
    fn staged_apply_and_rename_recover_by_identity_and_undo_ignores_rebuilt_entry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let yaml = dir.path().join("dictionary.yaml");
        let db = dir.path().join("learning.sqlite3");
        let mut dictionary = Dictionary::open(&yaml)?;
        let mut learning = LearningStore::open(&db, 0.0)?;
        let job = enqueue(&mut learning, "apply", 0.0)?;
        let choice = decision("GitHub", "github");
        let (mutation, edit) = dictionary.plan_add(&choice.term, &json!(choice.aliases))?;
        learning.journal(&job.id, &choice, &mutation, "automatic", 1.0)?;
        learning.stage(
            &job.id,
            &StagedMutation::Apply {
                edit,
                previous: None,
            },
        )?;
        drop(learning);
        drop(dictionary);
        dictionary = Dictionary::open(&yaml)?;
        learning = LearningStore::open(&db, 2.0)?;
        learning.recover_dictionary(&mut dictionary, 2.0)?;
        learning.recover_dictionary(&mut dictionary, 2.0)?;
        assert_eq!(learning.get(&job.id)?.unwrap().status, "applied");
        assert_eq!(dictionary.entries.len(), 1);
        let edit = dictionary.plan_update("GitHub", "GitHub Desktop", &json!(["github"]), None)?;
        learning.stage("rename", &StagedMutation::Rename(edit))?;
        drop(learning);
        drop(dictionary);
        let mut dictionary = Dictionary::open(&yaml)?;
        let mut learning = LearningStore::open(&db, 3.0)?;
        // Crash after installing the YAML but before SQLite finalization.
        let staged: String = learning.connection.query_row(
            "SELECT staged_json FROM dictionary_mutations WHERE id='rename'",
            [],
            |row| row.get(0),
        )?;
        let StagedMutation::Rename(edit) = serde_json::from_str(&staged)? else {
            panic!("missing rename")
        };
        assert!(dictionary.apply_edit(&edit)?);
        drop(dictionary);
        let mut dictionary = Dictionary::open(&yaml)?;
        learning.recover_dictionary(&mut dictionary, 4.0)?;
        learning.recover_dictionary(&mut dictionary, 5.0)?;
        dictionary.add("GitHub", &json!(["github"]))?;
        assert!(learning.undo(&job.id, &mut dictionary, 6.0)?);
        assert_eq!(dictionary.entries[0].term, "GitHub Desktop");
        assert_eq!(dictionary.entries[1].aliases, ["github"]);

        let job = enqueue(&mut learning, "rebuild", 7.0)?;
        learning.apply(
            &job,
            &decision("Rust", "rust"),
            &mut dictionary,
            "automatic",
            7.0,
        )?;
        dictionary.remove("Rust")?;
        dictionary.add("Rust", &json!(["rust"]))?;
        assert!(learning.undo(&job.id, &mut dictionary, 8.0)?);
        assert!(
            dictionary
                .entries
                .iter()
                .any(|entry| entry.term == "Rust" && entry.aliases == ["rust"])
        );
        Ok(())
    }

    #[test]
    fn reject_many_rolls_back_the_entire_batch_on_a_late_error() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = LearningStore::open(&dir.path().join("learning.sqlite3"), 0.0)?;
        let ids = (0..20)
            .map(|i| {
                let job = enqueue(&mut store, &format!("observation-{i}"), f64::from(i))?;
                store.finish(
                    &job.id,
                    "review",
                    &decision(&format!("term-{i}"), &format!("alias-{i}")),
                    None,
                    20.0,
                )?;
                Ok(job.id)
            })
            .collect::<Result<Vec<_>>>()?;
        store.connection.execute_batch(&format!(
            "CREATE TRIGGER fail_last BEFORE UPDATE ON dictionary_learning_jobs
             WHEN NEW.id='{}' AND NEW.status='ignored'
             BEGIN SELECT RAISE(ABORT, 'last reject failed'); END;",
            ids[19],
        ))?;
        assert!(store.reject_many(&ids, 21.0).is_err());
        assert!(store.list(20)?.iter().all(|job| job.status == "review"));
        let suppressed: usize = store.connection.query_row(
            "SELECT COUNT(*) FROM dictionary_learning_suppressed",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(suppressed, 0);
        store.connection.execute_batch("DROP TRIGGER fail_last")?;
        assert_eq!(store.reject_many(&ids, 22.0)?, 20);
        assert!(store.list(20)?.iter().all(|job| job.status == "ignored"));
        Ok(())
    }

    #[test]
    fn active_backlog_and_projected_pages_are_bounded() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = LearningStore::open(&dir.path().join("learning.sqlite3"), 0.0)?;
        for i in 0..MAX_ACTIVE_JOBS {
            enqueue(&mut store, &format!("queued-{i}"), i as f64)?;
        }
        assert!(
            store
                .enqueue(&[json!({"observation_id":"overflow"})], 1001.0)?
                .is_empty()
        );
        let first = store.list_display(Some((500, 0)))?;
        let second = store.list_display(Some((100, 100)))?;
        assert_eq!(first.len(), 100);
        assert_eq!(second.len(), 100);
        assert!(first[99].created_at > second[0].created_at);
        assert!(first.iter().all(|item| item.evidence.is_null()));
        assert_eq!(store.list_display(None)?.len(), MAX_ACTIVE_JOBS);
        Ok(())
    }

    #[test]
    fn bulk_reject_resolves_each_mapping_once_and_marks_its_duplicate_reviews() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = LearningStore::open(&dir.path().join("learning.sqlite3"), 0.0)?;
        let first = enqueue(&mut store, "first", 1.0)?;
        let second = enqueue(&mut store, "second", 2.0)?;
        let review = decision("Rust", "rust");
        // Simulate old duplicate rows from a previous schema.
        for job in [&first, &second] {
            store.finish_row(&job.id, "review", &review, None, 3.0)?;
        }
        assert_eq!(
            store.reject_many(
                &[first.id.clone(), second.id.clone(), first.id.clone()],
                4.0
            )?,
            1
        );
        assert_eq!(store.get(&first.id)?.unwrap().result.unwrap().action, "add");
        assert_eq!(
            store.get(&second.id)?.unwrap().result.unwrap().reason_code,
            "superseded_by_rejected"
        );
        Ok(())
    }

    #[test]
    fn batched_review_metadata_preserves_minimum_counts_and_first_conflicting_alias() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let mut store = LearningStore::open(&dir.path().join("learning.sqlite3"), 0.0)?;
        for (alias, term, source, time) in [
            ("alias", "term", "first", 1),
            ("alias", "term", "second", 2),
            ("other", "term", "first", 1),
            ("alias", "older", "first", 4),
            ("alias", "preferred", "first", 5),
            ("other", "later", "first", 6),
        ] {
            store.connection.execute(
                "INSERT INTO dictionary_learning_confirmations VALUES(?1,?2,?3,?4)",
                params![alias, term, source, time],
            )?;
        }
        let mut conflicting = decision("Term", "ALIAS");
        conflicting.aliases.push("Other".into());
        conflicting.reason_code = "conflicting_corrections".into();
        let one = enqueue(&mut store, "one", 10.0)?;
        let two = enqueue(&mut store, "two", 11.0)?;
        store.finish(&one.id, "review", &conflicting, None, 12.0)?;
        store.finish(&two.id, "review", &decision("term", "alias"), None, 12.0)?;
        let results = store.review_metadata_batch(&store.list_for_ui(100)?)?;
        assert_eq!(results[&one.id], (1, Some("preferred".into())));
        assert_eq!(results[&two.id], (2, None));
        Ok(())
    }

    #[test]
    fn retention_keeps_recent_history_and_siblings_of_pending_jobs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = LearningStore::open(&dir.path().join("learning.sqlite3"), 0.0)?;
        let tx = store.connection.transaction()?;
        tx.execute_batch(
            "WITH RECURSIVE numbers(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM numbers WHERE i<504)
             INSERT INTO dictionary_learning_jobs(id,evidence_json,status,created_at,updated_at,observation_id)
             SELECT 'terminal-'||i,'{}',CASE WHEN i%2=0 THEN 'applied' ELSE 'ignored' END,
                    i,i,CASE WHEN i=0 THEN 'pending-group' ELSE 'terminal-'||i END FROM numbers;
             INSERT INTO dictionary_learning_jobs(id,evidence_json,status,created_at,updated_at,observation_id)
             VALUES('pending','{}','pending',0,0,'pending-group');
             INSERT INTO dictionary_learning_confirmations VALUES('alias','term','expired',0);
             INSERT INTO dictionary_learning_confirmations VALUES('alias','term','recent',86400);",
        )?;
        tx.commit()?;
        store.prune_if_due(180.5 * 86_400.0)?;
        assert_eq!(store.list(1000)?.len(), 502);
        assert!(store.get("terminal-0")?.is_some());
        assert!(store.get("terminal-1")?.is_none());
        assert!(store.get("terminal-4")?.is_none());
        assert!(store.get("terminal-5")?.is_some());
        let remaining: String = store.connection.query_row(
            "SELECT source_id FROM dictionary_learning_confirmations",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(remaining, "recent");
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_drains_an_apply_already_between_journal_and_yaml() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut worker, _) = LearningWorker::open(dir.path().to_owned(), 1.0).await?;
        let (journaled, journal) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let receipt = worker.submit(move |store, dictionary| -> Result<()> {
            let job = enqueue(store, "shutdown", 1.0)?;
            let result = decision("GitHub", "github");
            let mutation = dictionary.add_journaled("GitHub", &json!(["github"]), |mutation| {
                store.journal(&job.id, &result, mutation, "automatic", 1.0)?;
                let _ = journaled.send(());
                wait.recv_timeout(Duration::from_secs(5))?;
                Ok(())
            })?;
            store.finish(&job.id, "applied", &result, Some(&mutation), 1.0)
        })?;
        journal.await?;
        drop(receipt);
        let mut close = Box::pin(worker.close());
        assert!(futures_util::poll!(&mut close).is_pending());
        release.send(())?;
        close.await?;

        let dictionary = Dictionary::open(&dir.path().join("dictionary.yaml"))?;
        assert_eq!(dictionary.entries[0].term, "GitHub");
        let mut store = LearningStore::open(&dir.path().join("dictionary-learning.sqlite3"), 2.0)?;
        assert_eq!(store.list(1)?[0].status, "applied");
        assert!(store.claim(2.0)?.is_none());
        Ok(())
    }
}
